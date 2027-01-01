//! Maps validated keyword settings to real cell ranges of terminal snapshots.
//!
//! @author kongweiguang

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use kerminal_application::preferences::{
    TerminalKeywordHighlightMatchMode, TerminalKeywordHighlightRule,
    TerminalKeywordHighlightSettings, TerminalKeywordHighlightStyle,
    settings::TerminalKeywordTriggerAction,
};
use kerminal_domain::identity::SessionId;
use kerminal_terminal::snapshot::{
    RenderSnapshot, TerminalPoint, TerminalRgb, TerminalRow, TerminalTextCellSpan,
};
use regex::{Regex, RegexBuilder};

const MAX_KEYWORD_OVERLAYS: usize = 1_000;
const MAX_LOGICAL_LINE_BYTES: usize = 64 * 1024;
const REGEX_SIZE_LIMIT_BYTES: usize = 1024 * 1024;

/// Resolved styles for the keyword overlay; the Canvas never guesses setting semantics or current theme colors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeywordCellStyle {
    pub foreground: Option<TerminalRgb>,
    pub background: Option<TerminalRgb>,
}

/// A single keyword match can span multiple styled runs or soft-wrapped terminal lines.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeywordCellMatch {
    pub range: Range<TerminalPoint>,
    pub style: KeywordCellStyle,
}

#[derive(Clone)]
struct CompiledKeywordRule {
    regex: Regex,
    whole_word: bool,
    style: KeywordCellStyle,
    trigger_id: String,
    trigger_action: TerminalKeywordTriggerAction,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CacheKey {
    session_id: SessionId,
    revision: u64,
    scrollback_offset: usize,
    columns: u16,
    row_count: usize,
    first_line: Option<i64>,
    last_line: Option<i64>,
    grid_epoch: u64,
    screen_epoch: u64,
    rule_generation: u64,
}

struct CachedProjection {
    key: CacheKey,
    matches: Arc<[KeywordCellMatch]>,
}

struct FailedCompilation {
    settings: TerminalKeywordHighlightSettings,
    dark_theme: bool,
    message: String,
}

#[derive(Default)]
struct LogicalLine {
    text: String,
    mappings: Vec<CellMapping>,
}

#[derive(Clone)]
struct CellMapping {
    bytes: Range<usize>,
    line: i64,
    columns: Range<u16>,
}

/// Precompiles and caches rule mappings, avoiding rebuilding regexes or recomputing column widths for visible terminal text every frame.
pub struct KeywordOverlayProjector {
    settings: Option<TerminalKeywordHighlightSettings>,
    dark_theme: bool,
    rules: Arc<[CompiledKeywordRule]>,
    generation: u64,
    cache: RefCell<Option<CachedProjection>>,
    failed_compilation: Option<FailedCompilation>,
}

impl Default for KeywordOverlayProjector {
    /// Starts with no keywords preseeded, waiting for Root to inject loaded user settings.
    fn default() -> Self {
        Self {
            settings: None,
            dark_theme: true,
            rules: Arc::from([]),
            generation: 0,
            cache: RefCell::new(None),
            failed_compilation: None,
        }
    }
}

impl KeywordOverlayProjector {
    /// Recompiles only on config or theme changes; repeated invalid input reuses the error and keeps the previous valid projection.
    pub fn update(
        &mut self,
        settings: TerminalKeywordHighlightSettings,
        dark_theme: bool,
    ) -> Result<bool, String> {
        if self.settings.as_ref() == Some(&settings) && self.dark_theme == dark_theme {
            return Ok(false);
        }

        if let Some(failed) = self.failed_compilation.as_ref()
            && failed.settings == settings
            && failed.dark_theme == dark_theme
        {
            return Err(failed.message.clone());
        }

        let compiled = match compile_rules(&settings, dark_theme) {
            Ok(compiled) => compiled,
            Err(message) => {
                self.failed_compilation = Some(FailedCompilation {
                    settings,
                    dark_theme,
                    message: message.clone(),
                });
                return Err(message);
            }
        };
        self.settings = Some(settings);
        self.dark_theme = dark_theme;
        self.rules = Arc::from(compiled);
        self.generation = self.generation.wrapping_add(1);
        *self.cache.borrow_mut() = None;
        self.failed_compilation = None;
        Ok(true)
    }

    /// Keyword highlighting is completely disabled while a full-screen TUI uses the alternate screen; search and selection remain independent projections.
    ///
    /// This check must precede the cache lookup, so an alternate-screen snapshot never hits a stale normal-screen projection.
    pub fn project(&self, snapshot: &RenderSnapshot) -> Arc<[KeywordCellMatch]> {
        if snapshot.modes.alternate_screen {
            return Arc::from([]);
        }
        if self.rules.is_empty() || snapshot.size.columns() == 0 {
            return Arc::from([]);
        }
        let key = projection_key(snapshot, self.generation);
        if let Some(cached) = self.cache.borrow().as_ref()
            && cached.key == key
        {
            return cached.matches.clone();
        }

        let matches = project_visible_rows(&self.rules, snapshot.size.columns(), &snapshot.rows);
        *self.cache.borrow_mut() = Some(CachedProjection {
            key,
            matches: matches.clone(),
        });
        matches
    }
}

/// New hits carry only rule identity and action; notifications never leak terminal body text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct KeywordTrigger {
    pub rule_id: String,
    pub action: TerminalKeywordTriggerAction,
}

/// Bounded dedup window for continuous observation of one session; the first frame only establishes a baseline instead of treating history as new output.
#[derive(Default)]
pub(crate) struct KeywordTriggerTracker {
    settings: Option<TerminalKeywordHighlightSettings>,
    rules: Vec<CompiledKeywordRule>,
    seen: HashSet<KeywordTriggerIdentity>,
    order: VecDeque<KeywordTriggerIdentity>,
    initialized: bool,
    grid_epoch: Option<u64>,
    screen_epoch: Option<u64>,
    revision: Option<u64>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct KeywordTriggerIdentity {
    rule_id: String,
    absolute_line: i128,
    column: u16,
    content_hash: u64,
}

const MAX_TRIGGER_IDENTITIES: usize = 4096;
const MAX_TRIGGER_EVENTS: usize = 32;
const MAX_TRIGGER_SCANS: usize = MAX_TRIGGER_IDENTITIES;

impl KeywordTriggerTracker {
    /// Drops the dedup window and rebuilds the baseline on the next normal-screen frame; screen switches, alternate screen, and rule changes share this action.
    fn invalidate_baseline(&mut self) {
        self.seen.clear();
        self.order.clear();
        self.initialized = false;
    }

    /// Only emits events for first-seen matches; repaints, duplicate snapshots, historical scrolling, and alternate-screen content never re-notify.
    ///
    /// Screen generation is compared before scanning: late old revisions are ignored directly, and entering the alternate screen only updates the watermark and invalidates the baseline;
    /// exiting or async sampling skips alternate-screen frames and rebuilds the baseline via the generation change, without backfilling normal-screen history.
    ///
    /// @author kongweiguang
    pub(crate) fn observe(
        &mut self,
        settings: &TerminalKeywordHighlightSettings,
        snapshot: &RenderSnapshot,
    ) -> Result<Vec<KeywordTrigger>, String> {
        if self.settings.as_ref() != Some(settings) {
            self.rules = compile_rules(settings, false)?;
            self.settings = Some(settings.clone());
            self.invalidate_baseline();
            self.grid_epoch = None;
            self.screen_epoch = None;
        }
        if self
            .revision
            .is_some_and(|revision| snapshot.revision < revision)
        {
            return Ok(Vec::new());
        }
        self.revision = Some(snapshot.revision);
        let generation_changed = self.grid_epoch != Some(snapshot.grid_epoch)
            || self.screen_epoch != Some(snapshot.modes.screen_epoch);
        self.grid_epoch = Some(snapshot.grid_epoch);
        self.screen_epoch = Some(snapshot.modes.screen_epoch);
        if snapshot.modes.alternate_screen {
            self.invalidate_baseline();
            return Ok(Vec::new());
        }
        if generation_changed || !self.initialized {
            self.invalidate_baseline();
        }
        let mut events = Vec::new();
        let mut budget = MAX_TRIGGER_SCANS;
        let mut logical = LogicalLine::default();
        for row in snapshot.rows.iter() {
            append_row(&mut logical, row, snapshot.size.columns());
            if !row.wrapped || logical.text.len() >= MAX_LOGICAL_LINE_BYTES {
                self.observe_line(&logical, snapshot.scroll_origin, &mut events, &mut budget);
                logical = LogicalLine::default();
                if budget == 0 {
                    break;
                }
            }
        }
        if !logical.text.is_empty() && budget > 0 {
            self.observe_line(&logical, snapshot.scroll_origin, &mut events, &mut budget);
        }
        self.initialized = true;
        Ok(events)
    }

    /// Generates stable witnesses from logical lines and real cell mappings; the queue is bounded and per-frame event count is capped.
    ///
    /// @author kongweiguang
    fn observe_line(
        &mut self,
        logical: &LogicalLine,
        scroll_origin: u64,
        events: &mut Vec<KeywordTrigger>,
        budget: &mut usize,
    ) {
        for rule in &self.rules {
            if rule.trigger_action == TerminalKeywordTriggerAction::None {
                continue;
            }
            for matched in rule.regex.find_iter(&logical.text) {
                if *budget == 0 {
                    return;
                }
                *budget -= 1;
                if matched.start() == matched.end()
                    || rule.whole_word && !whole_word_match(&logical.text, matched.range())
                {
                    continue;
                }
                let Some(range) = mapped_cell_ranges(&logical.mappings, matched.range())
                    .into_iter()
                    .next()
                else {
                    continue;
                };
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                matched.as_str().hash(&mut hasher);
                let identity = KeywordTriggerIdentity {
                    rule_id: rule.trigger_id.clone(),
                    absolute_line: i128::from(scroll_origin) + i128::from(range.start.line),
                    column: range.start.column,
                    content_hash: hasher.finish(),
                };
                if self.seen.contains(&identity)
                    || self.initialized && events.len() >= MAX_TRIGGER_EVENTS
                {
                    continue;
                }
                self.seen.insert(identity.clone());
                self.order.push_back(identity);
                while self.order.len() > MAX_TRIGGER_IDENTITIES {
                    if let Some(old) = self.order.pop_front() {
                        self.seen.remove(&old);
                    }
                }
                if self.initialized {
                    events.push(KeywordTrigger {
                        rule_id: rule.trigger_id.clone(),
                        action: rule.trigger_action,
                    });
                }
            }
        }
    }
}

/// Precompiles bounded regexes and resolves legacy preset colors or custom colors for the current light/dark theme into RGB.
fn compile_rules(
    settings: &TerminalKeywordHighlightSettings,
    dark_theme: bool,
) -> Result<Vec<CompiledKeywordRule>, String> {
    if !settings.enabled {
        return Ok(Vec::new());
    }

    settings
        .rules
        .iter()
        .filter(|rule| rule.enabled)
        .map(|rule| compile_rule(rule, dark_theme))
        .collect()
}

/// Compiles expressions per rule pattern and binds theme colors; if any rule is invalid, no half-applied configuration is committed.
fn compile_rule(
    rule: &TerminalKeywordHighlightRule,
    dark_theme: bool,
) -> Result<CompiledKeywordRule, String> {
    let source = match rule.match_mode {
        TerminalKeywordHighlightMatchMode::Regex => rule.pattern.clone(),
        TerminalKeywordHighlightMatchMode::Literal
        | TerminalKeywordHighlightMatchMode::WholeWord => regex::escape(&rule.pattern),
    };
    let regex = RegexBuilder::new(&source)
        .case_insensitive(!rule.case_sensitive)
        .size_limit(REGEX_SIZE_LIMIT_BYTES)
        .dfa_size_limit(REGEX_SIZE_LIMIT_BYTES)
        .build()
        .map_err(|_| "终端关键词规则无效".to_owned())?;

    Ok(CompiledKeywordRule {
        regex,
        whole_word: rule.match_mode == TerminalKeywordHighlightMatchMode::WholeWord,
        style: keyword_style(rule, dark_theme),
        trigger_id: rule.id.clone(),
        trigger_action: rule.trigger_action,
    })
}

/// Builds bounded logical text for visible lines, joining soft wraps while keeping hard line breaks separate.
fn project_visible_rows(
    rules: &[CompiledKeywordRule],
    columns: u16,
    rows: &[TerminalRow],
) -> Arc<[KeywordCellMatch]> {
    let mut logical = LogicalLine::default();
    let mut matches = Vec::new();

    for row in rows {
        append_row(&mut logical, row, columns);
        if !row.wrapped || logical.text.len() >= MAX_LOGICAL_LINE_BYTES {
            project_logical_line(rules, &logical, &mut matches);
            logical = LogicalLine::default();
            if matches.len() >= MAX_KEYWORD_OVERLAYS {
                break;
            }
        }
    }
    if !logical.text.is_empty() && matches.len() < MAX_KEYWORD_OVERLAYS {
        project_logical_line(rules, &logical, &mut matches);
    }
    Arc::from(matches)
}

/// Assembles logical lines from runs and the engine-provided UTF-8-to-cell mapping, without inferring wide-character columns from character counts.
fn append_row(logical: &mut LogicalLine, row: &TerminalRow, columns: u16) {
    let mut next_column = 0_u16;
    for run in row.runs.iter() {
        let start_column = run.start_column.min(columns);
        if start_column > next_column {
            append_cell_gap(logical, row.absolute_line, next_column..start_column);
        }
        if logical.text.len() >= MAX_LOGICAL_LINE_BYTES {
            return;
        }
        let text_start = logical.text.len();
        let remaining = MAX_LOGICAL_LINE_BYTES.saturating_sub(text_start);
        let run_end = previous_char_boundary(&run.text, run.text.len().min(remaining));
        logical.text.push_str(&run.text[..run_end]);
        for span in run.cell_spans.iter() {
            append_span_mapping(
                &mut logical.mappings,
                text_start,
                row.absolute_line,
                span,
                run_end,
                columns,
            );
        }
        next_column = run.end_column.max(next_column).min(columns);
        if run_end < run.text.len() {
            return;
        }
    }
}

/// Builds per-column mappings for unoccupied empty cells between runs, so rules containing spaces are also highlighted accurately.
fn append_cell_gap(logical: &mut LogicalLine, line: i64, columns: Range<u16>) {
    for column in columns {
        if logical.text.len() >= MAX_LOGICAL_LINE_BYTES {
            return;
        }
        let start = logical.text.len();
        logical.text.push(' ');
        logical.mappings.push(CellMapping {
            bytes: start..start + 1,
            line,
            columns: column..column.saturating_add(1),
        });
    }
}

/// Accepts valid grapheme mappings from the engine, trims columns outside the viewport, and rejects illegal UTF-8 ranges.
fn append_span_mapping(
    mappings: &mut Vec<CellMapping>,
    text_start: usize,
    line: i64,
    span: &TerminalTextCellSpan,
    text_len: usize,
    columns: u16,
) {
    if span.byte_range.start >= span.byte_range.end
        || span.byte_range.end > text_len
        || span.column_range.start >= span.column_range.end
    {
        return;
    }
    let start_column = span.column_range.start.min(columns);
    let end_column = span.column_range.end.min(columns);
    if start_column >= end_column {
        return;
    }
    mappings.push(CellMapping {
        bytes: text_start + span.byte_range.start..text_start + span.byte_range.end,
        line,
        columns: start_column..end_column,
    });
}

/// Applies first-match-wins per rule and maps hit byte ranges back to one or more in-line cell overlays.
fn project_logical_line(
    rules: &[CompiledKeywordRule],
    logical: &LogicalLine,
    output: &mut Vec<KeywordCellMatch>,
) {
    if logical.text.is_empty() || output.len() >= MAX_KEYWORD_OVERLAYS {
        return;
    }

    let mut claimed: Vec<Range<usize>> = Vec::new();
    for rule in rules {
        for matched in rule.regex.find_iter(&logical.text) {
            if matched.start() == matched.end()
                || rule.whole_word && !whole_word_match(&logical.text, matched.range())
                || claimed
                    .iter()
                    .any(|existing| ranges_overlap(existing, &matched.range()))
            {
                continue;
            }
            let ranges = mapped_cell_ranges(&logical.mappings, matched.range());
            if ranges.is_empty() {
                continue;
            }
            claimed.push(matched.range());
            output.extend(ranges.into_iter().map(|range| KeywordCellMatch {
                range,
                style: rule.style,
            }));
            if output.len() >= MAX_KEYWORD_OVERLAYS {
                return;
            }
        }
    }
}

/// Rejects partial-word matches between adjacent Unicode letters, digits, or underscores, consistent with user configuration semantics.
fn whole_word_match(text: &str, matched: Range<usize>) -> bool {
    let is_word = |character: char| character.is_alphanumeric() || character == '_';
    let before = text[..matched.start].chars().next_back();
    let after = text[matched.end..].chars().next();
    !before.is_some_and(is_word) && !after.is_some_and(is_word)
}

/// Checks overlap of two UTF-8 half-open ranges, used to maintain first-rule priority in the configuration array.
fn ranges_overlap(first: &Range<usize>, second: &Range<usize>) -> bool {
    first.start < second.end && second.start < first.end
}

/// Splits a hit into ranges sorted by terminal line, supporting color-run boundaries and Alacritty soft wraps.
fn mapped_cell_ranges(
    mappings: &[CellMapping],
    matched: Range<usize>,
) -> Vec<Range<TerminalPoint>> {
    let mut ranges: Vec<Range<TerminalPoint>> = Vec::new();
    for mapping in mappings
        .iter()
        .filter(|mapping| mapping.bytes.start < matched.end && matched.start < mapping.bytes.end)
    {
        let start = TerminalPoint {
            line: mapping.line,
            column: mapping.columns.start,
        };
        let end = TerminalPoint {
            line: mapping.line,
            column: mapping.columns.end,
        };
        if let Some(previous) = ranges.last_mut()
            && previous.end.line == mapping.line
            && mapping.columns.start <= previous.end.column
        {
            previous.end.column = previous.end.column.max(mapping.columns.end);
        } else {
            ranges.push(start..end);
        }
    }
    ranges
}

/// Resolves preset colors and custom hex colors for the corresponding theme, safely falling back to the yellow preset when custom color is missing.
fn keyword_style(rule: &TerminalKeywordHighlightRule, dark_theme: bool) -> KeywordCellStyle {
    use TerminalKeywordHighlightStyle as Style;

    if rule.style == Style::Custom
        && let Some(colors) = rule.custom_colors.as_ref()
    {
        let pair = if dark_theme {
            &colors.dark
        } else {
            &colors.light
        };
        return KeywordCellStyle {
            foreground: pair.foreground.as_deref().and_then(parse_hex_color),
            background: pair.background.as_deref().and_then(parse_hex_color),
        };
    }

    let (foreground, background) = match rule.style {
        Style::Red => (
            rgb_value(0xfca5a5, 0x991b1b, dark_theme),
            rgb_value(0x450a0a, 0xfee2e2, dark_theme),
        ),
        Style::Orange => (
            rgb_value(0xfdba74, 0x9a3412, dark_theme),
            rgb_value(0x431407, 0xffedd5, dark_theme),
        ),
        Style::Yellow | Style::Custom => (
            rgb_value(0xfde047, 0x854d0e, dark_theme),
            rgb_value(0x422006, 0xfef9c3, dark_theme),
        ),
        Style::Green => (
            rgb_value(0x86efac, 0x166534, dark_theme),
            rgb_value(0x052e16, 0xdcfce7, dark_theme),
        ),
        Style::Cyan => (
            rgb_value(0x67e8f9, 0x155e75, dark_theme),
            rgb_value(0x083344, 0xcffafe, dark_theme),
        ),
        Style::Blue => (
            rgb_value(0x93c5fd, 0x1e40af, dark_theme),
            rgb_value(0x172554, 0xdbeafe, dark_theme),
        ),
        Style::Purple => (
            rgb_value(0xd8b4fe, 0x6b21a8, dark_theme),
            rgb_value(0x3b0764, 0xf3e8ff, dark_theme),
        ),
        Style::Pink => (
            rgb_value(0xf9a8d4, 0x9d174d, dark_theme),
            rgb_value(0x500724, 0xfce7f3, dark_theme),
        ),
    };
    KeywordCellStyle {
        foreground: Some(TerminalRgb::new(
            ((foreground >> 16) & 0xff) as u8,
            ((foreground >> 8) & 0xff) as u8,
            (foreground & 0xff) as u8,
        )),
        background: Some(TerminalRgb::new(
            ((background >> 16) & 0xff) as u8,
            ((background >> 8) & 0xff) as u8,
            (background & 0xff) as u8,
        )),
    }
}

/// Reads the real color from `#RRGGBB` config values; application settings already validate the format, and defensive parsing avoids UI crashes.
fn parse_hex_color(value: &str) -> Option<TerminalRgb> {
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let rgb = u32::from_str_radix(hex, 16).ok()?;
    Some(TerminalRgb::new(
        ((rgb >> 16) & 0xff) as u8,
        ((rgb >> 8) & 0xff) as u8,
        (rgb & 0xff) as u8,
    ))
}

/// Selects the light or dark RGB encoding of a preset color based on the theme.
fn rgb_value(dark: u32, light: u32, dark_theme: bool) -> u32 {
    if dark_theme { dark } else { light }
}

/// Moves a truncation point back to a valid UTF-8 boundary, avoiding `String::truncate` panics on overlong terminal lines.
fn previous_char_boundary(text: &str, mut offset: usize) -> usize {
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// Uses visible snapshot identities for the cache key, so scrolling, resize, output, and rule updates naturally invalidate stale hits.
///
/// `grid_epoch` covers resize and topology changes, while `screen_epoch` covers alternate-screen entry/exit within the same block; both advance
/// on screen switches but correspond to coordinate-space and screen-control-sequence generations respectively, so keeping both fields prevents false reuse when either source is missing.
fn projection_key(snapshot: &RenderSnapshot, rule_generation: u64) -> CacheKey {
    CacheKey {
        session_id: snapshot.session_id.clone(),
        revision: snapshot.revision,
        scrollback_offset: snapshot.scrollback_offset,
        columns: snapshot.size.columns(),
        row_count: snapshot.rows.len(),
        first_line: snapshot.rows.first().map(|row| row.absolute_line),
        last_line: snapshot.rows.last().map(|row| row.absolute_line),
        grid_epoch: snapshot.grid_epoch,
        screen_epoch: snapshot.modes.screen_epoch,
        rule_generation,
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/keyword_triggers_wp3b.rs"]
mod trigger_tests;

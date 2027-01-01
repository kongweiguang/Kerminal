//! Inline/menu suggestions for brief input projections and secure acceptance plans.
//!
//! The trusted Shell-edited snapshot is the authoritative source of the actual input; never reconstruct the command line from the terminal output.
//!
//! @author kongweiguang

use std::fmt;

use kerminal_core::model::{
    commands::{
        CommandSuggestionActivation, CommandSuggestionCandidate, CommandSuggestionSensitivity,
        SuggestionPresentation, SuggestionQueryMode,
    },
    sessions::SessionOwner,
};
use kerminal_core::{
    commands::{TerminalSuggestionBatch, TerminalSuggestionQuery},
    sessions::{
        SHELL_EDITING_MAX_INPUT_CHARACTERS, SHELL_EDITING_MAX_SUFFIX_BYTES, ShellEditingSnapshot,
        TerminalCommandAvailability, TerminalCommandContext, TerminalCommandContextVersion,
        UiSessionBinding,
    },
};
use kerminal_terminal::input::{InputModifiers, KeyPhase, TerminalInputEvent, TerminalKey};
use tokio_util::sync::CancellationToken;
use unicode_segmentation::UnicodeSegmentation;

const MAX_INPUT_CHARACTERS: usize = SHELL_EDITING_MAX_INPUT_CHARACTERS;
const MAX_INPUT_BYTES: usize = 32_000;
const MAX_CANDIDATES: usize = 20;

/// The accepted results will always be in the original UI format and corresponding terminal versions. When the calling parties write data one by one, they must use the newly returned version of those data.
#[derive(Clone, Eq, PartialEq)]
pub struct TerminalSuggestionAcceptance {
    pub binding: UiSessionBinding,
    pub expected_context: TerminalCommandContextVersion,
    pub request_generation: u64,
    pub candidate_id: String,
    pub provider: kerminal_core::model::commands::SuggestionProviderKind,
    pub source_id: Option<String>,
    pub activation: CommandSuggestionActivation,
    pub input_before: String,
    pub input_after: String,
    pub cursor_after: usize,
    pub replacement_text: String,
    pub events: Vec<TerminalInputEvent>,
    /// The write operation must use the actual snapshot that generated the candidate. In case of a missing snapshot, the UI should not revert to the old write path.
    pub shell_snapshot: Option<ShellEditingSnapshot>,
}

impl fmt::Debug for TerminalSuggestionAcceptance {
    /// The accepted plan may include credentials that have not been submitted yet. The diagnosis only shows the identity and length of the credentials, without printing out the actual text or candidate identifiers.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TerminalSuggestionAcceptance")
            .field("binding", &self.binding)
            .field("expected_context", &self.expected_context)
            .field("request_generation", &self.request_generation)
            .field("provider", &self.provider)
            .field("activation", &self.activation)
            .field("input_before", &"[redacted]")
            .field("input_after", &"[redacted]")
            .field("replacement_text", &"[redacted]")
            .field("event_count", &self.events.len())
            .field("shell_snapshot", &self.shell_snapshot)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Projection {
    binding: UiSessionBinding,
    version: TerminalCommandContextVersion,
    input: String,
    cursor: usize,
    mode: SuggestionQueryMode,
}

enum ProjectionInputUpdate {
    Updated(String, usize),
    NoChange,
    Invalid,
}

/// Only those candidates that fully match the current session/prompt/input version are displayed. Late queries cannot override the newly entered data.
#[derive(Default)]
pub struct InlineSuggestionController {
    projection: Option<Projection>,
    query: Option<TerminalSuggestionQuery>,
    batch: Option<TerminalSuggestionBatch>,
    query_cancellation: Option<CancellationToken>,
    /// When data has been added to the queue, but there is still no final acknowledgment, the old query can be used to maintain the menu state. However, the system cannot accept any new results from this query.
    suspended: bool,
    next_request_generation: u64,
}

impl InlineSuggestionController {
    /// Create an empty controller. Only fresh, reliable runtime contexts can enable input projection.
    pub fn new() -> Self {
        Self::default()
    }

    /// Synchronize the OSC, owner, and generation status; Raw input, switching sessions, or full-screen mode will clear the candidates.
    pub fn observe_context(&mut self, context: &TerminalCommandContext) -> bool {
        if context.availability != TerminalCommandAvailability::Available
            || context.alternate_screen
            || !context.prompt_ready
            || !matches!(&context.owner, SessionOwner::Ui { .. })
        {
            self.clear();
            return false;
        }

        let binding = binding_for(context);
        let version = context.version();
        let Some(current) = self.projection.as_ref() else {
            if !context.prompt_line_empty {
                self.clear();
                return false;
            }
            self.projection = Some(empty_projection(binding, version));
            return true;
        };
        if current.binding == binding && current.version == version {
            return true;
        }

        let same_prompt = current.binding == binding
            && current.version.session_generation == version.session_generation
            && current.version.prompt_epoch == version.prompt_epoch;
        let next_tracked_input =
            current.version.input_generation.checked_add(1) == Some(version.input_generation);
        self.cancel_query();
        if same_prompt && next_tracked_input {
            if let Some(current) = self.projection.as_mut() {
                current.version = version;
            }
        } else {
            self.projection = Some(empty_projection(binding, version));
        }
        true
    }

    /// Create requests based on the text and Unicode cursor clearly maintained by the current GPUI, and cancel the high-cost queries of the previous generations.
    pub fn update_input(
        &mut self,
        context: &TerminalCommandContext,
        input: String,
        cursor: usize,
        mode: SuggestionQueryMode,
    ) -> Option<(TerminalSuggestionQuery, CancellationToken)> {
        if !self.observe_context(context) || !valid_input(&input, cursor) {
            self.clear();
            return None;
        }
        self.make_query(input, cursor, mode)
    }

    /// Precise matching of Shell operations allows for the recovery of lost lines, but it does not alter the meaning of the lifecycle context of previous commands.
    pub fn update_shell_snapshot(
        &mut self,
        context: &TerminalCommandContext,
        snapshot: &ShellEditingSnapshot,
        mode: SuggestionQueryMode,
    ) -> Option<(TerminalSuggestionQuery, CancellationToken)> {
        if snapshot.binding != binding_for(context)
            || snapshot.context != context.version()
            || !matches!(&context.owner, SessionOwner::Ui { .. })
            || !context.prompt_ready
            || context.alternate_screen
            || !valid_input(&snapshot.input, snapshot.cursor)
        {
            self.clear();
            return None;
        }
        self.projection = Some(Projection {
            binding: snapshot.binding.clone(),
            version: snapshot.context,
            input: snapshot.input.clone(),
            cursor: snapshot.cursor,
            mode,
        });
        self.make_query(snapshot.input.clone(), snapshot.cursor, mode)
    }

    /// Only the input that has been verified can be assigned to a specific generation. A unified entry ensures that the old provider tokens are revoked first.
    fn make_query(
        &mut self,
        input: String,
        cursor: usize,
        mode: SuggestionQueryMode,
    ) -> Option<(TerminalSuggestionQuery, CancellationToken)> {
        self.cancel_query();
        self.next_request_generation = self.next_request_generation.wrapping_add(1).max(1);

        let projection = self.projection.as_mut()?;
        projection.input = input.clone();
        projection.cursor = cursor;
        projection.mode = mode;
        let query = TerminalSuggestionQuery {
            binding: projection.binding.clone(),
            expected_context: projection.version,
            request_generation: self.next_request_generation,
            input,
            cursor,
            mode,
        };
        let cancellation = CancellationToken::new();
        self.query = Some(query.clone());
        self.batch = None;
        self.query_cancellation = Some(cancellation.clone());
        Some((query, cancellation))
    }

    /// Click once to update the unique input projection, after the UI event has been successfully written. Do not derive text or cursor positions from terminal output.
    pub fn apply_tracked_input(
        &mut self,
        context: &TerminalCommandContext,
        event: &TerminalInputEvent,
        mode: SuggestionQueryMode,
    ) -> Option<(TerminalSuggestionQuery, CancellationToken)> {
        let previous_version = self
            .projection
            .as_ref()
            .map(|projection| projection.version);
        if !self.observe_context(context) {
            return None;
        }
        let version_advanced = previous_version.is_some_and(|version| version != context.version());
        let projection = self.projection.as_ref()?;
        let input_before = projection.input.clone();
        let cursor_before = projection.cursor;
        let (input, cursor) = match edit_projection(&input_before, cursor_before, event) {
            ProjectionInputUpdate::Updated(input, cursor) => (input, cursor),
            ProjectionInputUpdate::NoChange if version_advanced => {
                return self.update_input(context, input_before, cursor_before, mode);
            }
            ProjectionInputUpdate::NoChange => return None,
            ProjectionInputUpdate::Invalid => {
                self.clear();
                return None;
            }
        };
        self.update_input(context, input, cursor, mode)
    }

    /// The menu shortcut keys for the Root user now reuse the tracked text and Unicode cursor information. There is no need to maintain a separate input buffer for this purpose.
    pub fn input_projection(&self) -> Option<(&str, usize)> {
        self.projection
            .as_ref()
            .map(|projection| (projection.input.as_str(), projection.cursor))
    }

    /// Confirmed to accept the suggestion. The current projection will still be bound to the controller. If you refuse the switch, old events will be replayed instead.
    pub fn projection_matches(
        &self,
        binding: &UiSessionBinding,
        version: TerminalCommandContextVersion,
    ) -> bool {
        self.projection.as_ref().is_some_and(|projection| {
            &projection.binding == binding && projection.version == version
        })
    }

    /// Only results from providers that completely match the requirements of the current activity query, as well as the latest version of session/prompt/input data, will be accepted.
    pub fn apply_batch(&mut self, mut batch: TerminalSuggestionBatch) -> bool {
        if !self.is_request_active() {
            return false;
        }
        let Some(query) = self.query.as_ref() else {
            return false;
        };
        let matches = batch.binding == query.binding
            && batch.expected_context == query.expected_context
            && batch.request_generation == query.request_generation
            && self.projection.as_ref().is_some_and(|projection| {
                projection.binding == query.binding && projection.version == query.expected_context
            });
        if !matches {
            return false;
        }
        let presentation = presentation_for(query.mode);
        batch.candidates.retain(|candidate| {
            candidate.sensitivity != CommandSuggestionSensitivity::Sensitive
                && (candidate.sensitivity != CommandSuggestionSensitivity::Dangerous
                    || query.mode == SuggestionQueryMode::Menu)
                && candidate.allowed_presentations.contains(&presentation)
                && valid_candidate(candidate, &query.input)
                && (candidate.activation == CommandSuggestionActivation::OpenSnippetPanel
                    && query.mode == SuggestionQueryMode::Menu
                    || appendable_suffix(candidate, query).is_some())
        });
        batch.candidates.truncate(MAX_CANDIDATES);
        self.batch = Some(batch);
        true
    }

    /// Only the candidates from the currently valid batch are used; any changes in input, context, or clearing will immediately render this list ineffective.
    pub fn candidates(&self) -> &[CommandSuggestionCandidate] {
        self.batch
            .as_ref()
            .map_or(&[], |batch| batch.candidates.as_slice())
    }

    /// The current request data is exposed for use by Root to generate ghosts and filter asynchronous errors. The second copy of the query data is not copied.
    ///
    /// @author kongweiguang
    pub fn current_query(&self) -> Option<&TerminalSuggestionQuery> {
        self.query.as_ref()
    }

    /// Convert the selected candidates into bounded terminals for inclusion in the plan. Avoid specifying the exact terminal address directly, to prevent bypassing the version check conducted by SessionService.
    pub fn accept(
        &mut self,
        candidate_id: &str,
        partial_accept: bool,
    ) -> Option<TerminalSuggestionAcceptance> {
        if !self.is_request_active() {
            return None;
        }
        let query = self.query.as_ref()?;
        let projection = self.projection.as_ref()?;
        let batch = self.batch.as_ref()?;
        if projection.binding != query.binding
            || projection.version != query.expected_context
            || batch.binding != query.binding
            || batch.expected_context != query.expected_context
            || batch.request_generation != query.request_generation
        {
            self.clear();
            return None;
        }
        let candidate = batch
            .candidates
            .iter()
            .find(|candidate| candidate.id == candidate_id)?;
        let replacement_end = accepted_replacement_end(candidate, query, partial_accept);
        let replacement_text = candidate
            .replacement_text
            .chars()
            .take(replacement_end)
            .collect::<String>();
        let (input_after, cursor_after, events) =
            build_edit_plan(query, candidate, replacement_text.as_str())?;
        let acceptance = TerminalSuggestionAcceptance {
            binding: query.binding.clone(),
            expected_context: query.expected_context,
            request_generation: query.request_generation,
            candidate_id: candidate.id.clone(),
            provider: candidate.provider,
            source_id: candidate.source_id.clone(),
            activation: candidate.activation,
            input_before: query.input.clone(),
            input_after,
            cursor_after,
            replacement_text,
            events,
            shell_snapshot: None,
        };
        self.batch = None;
        self.cancel_query();
        Some(acceptance)
    }

    /// When there is a blur, unknown editing, tab switching issues, or partial writing failures, the cancel request will be initiated and all acceptable states will be cleared.
    pub fn clear(&mut self) {
        self.cancel_query();
        self.projection = None;
        self.query = None;
        self.batch = None;
    }

    /// Cancel the current provider query and remove the old candidates. Keep the trusted input projections for UI feedback in case of errors, allowing for retrying.
    pub fn cancel_query(&mut self) {
        if let Some(cancellation) = self.query_cancellation.take() {
            cancellation.cancel();
        }
        self.query = None;
        self.batch = None;
        self.suspended = false;
    }

    /// The current result will be canceled immediately after being entered into the queue. However, the menu mode will remain active until the latest response from the same FIFO is received and used for further queries.
    pub fn suspend_query(&mut self) {
        if let Some(cancellation) = self.query_cancellation.take() {
            cancellation.cancel();
        }
        self.batch = None;
        self.suspended = true;
    }

    /// The removed generation cannot receive late results, nor can it be re-opened using the old input data for querying.
    pub fn is_request_active(&self) -> bool {
        !self.suspended
            && self.query.is_some()
            && self
                .query_cancellation
                .as_ref()
                .is_some_and(|cancellation| !cancellation.is_cancelled())
    }

    /// The menu shortcuts will only be available after the input has been confirmed. This prevents the use of old projections to create legitimate queries.
    pub fn is_suspended(&self) -> bool {
        self.suspended
    }
}

/// Extract the exact owner binding that can be written from the runtime context. Re-routing from the active tab is not allowed.
fn binding_for(context: &TerminalCommandContext) -> UiSessionBinding {
    UiSessionBinding {
        session_id: context.session_id.clone(),
        owner: context.owner.clone(),
        session_generation: context.session_generation,
    }
}

/// Limit the text length, cursor position, and control characters, ensuring that the Unicode scalar replacement range is bounded.
fn valid_input(input: &str, cursor: usize) -> bool {
    let characters = input.chars().count();
    characters <= MAX_INPUT_CHARACTERS
        && input.len() <= MAX_INPUT_BYTES
        && cursor <= characters
        && !input.chars().any(char::is_control)
}

/// Filter out invalid replacement intervals and control texts, to prevent the provider results from becoming indented, escaped, or otherwise causing issues during submission.
fn valid_candidate(candidate: &CommandSuggestionCandidate, input: &str) -> bool {
    let input_length = input.chars().count();
    let replacement_length = candidate.replacement_text.chars().count();
    candidate.replacement_range.start <= candidate.replacement_range.end
        && candidate.replacement_range.end <= input_length
        && candidate.score.is_finite()
        && safe_candidate_text(&candidate.id)
        && safe_candidate_text(&candidate.display_text)
        && safe_candidate_text(&candidate.suffix)
        && replacement_length <= MAX_INPUT_CHARACTERS
        && candidate.replacement_text.len() <= MAX_INPUT_BYTES
        && !candidate.replacement_text.chars().any(char::is_control)
        && candidate
            .description
            .as_deref()
            .is_none_or(safe_candidate_text)
        && candidate
            .source_explanation
            .as_deref()
            .is_none_or(safe_candidate_text)
        && candidate
            .merged_source_explanations
            .iter()
            .all(|value| safe_candidate_text(value))
}

/// Control the size of the visible text returned by the provider, and prevent terminal-controlled characters from contaminating the GPUI tags.
fn safe_candidate_text(value: &str) -> bool {
    value.chars().count() <= MAX_INPUT_CHARACTERS
        && value.len() <= MAX_INPUT_BYTES
        && !value.chars().any(char::is_control)
}

/// The query mode determines where the results are displayed; candidate items that are considered dangerous will only remain in the active menu if they are listed in the domain allowlist.
fn presentation_for(mode: SuggestionQueryMode) -> SuggestionPresentation {
    match mode {
        SuggestionQueryMode::Inline => SuggestionPresentation::Inline,
        SuggestionQueryMode::Menu => SuggestionPresentation::Menu,
    }
}

/// Only those suffixes that are strictly matched by the original text and can be added by the writer are displayed. The number of Unicode characters and the number of UTF-8 bytes are verified separately.
pub(crate) fn appendable_suffix<'a>(
    candidate: &'a CommandSuggestionCandidate,
    query: &TerminalSuggestionQuery,
) -> Option<&'a str> {
    if candidate.activation != CommandSuggestionActivation::Insert
        || query.cursor != query.input.chars().count()
        || candidate.replacement_range.end != query.cursor
        || candidate.replacement_range.start > query.cursor
    {
        return None;
    }
    let typed = query
        .input
        .chars()
        .skip(candidate.replacement_range.start)
        .collect::<String>();
    candidate
        .replacement_text
        .strip_prefix(&typed)
        .filter(|suffix| {
            !suffix.is_empty()
                && suffix.len() <= SHELL_EDITING_MAX_SUFFIX_BYTES
                && query.cursor + suffix.chars().count() <= SHELL_EDITING_MAX_INPUT_CHARACTERS
        })
}

/// Divide the candidate expressions according to their Unicode scalar boundaries. However, combined characters should not be truncated within individual graphemes.
fn accepted_replacement_end(
    candidate: &CommandSuggestionCandidate,
    query: &TerminalSuggestionQuery,
    partial_accept: bool,
) -> usize {
    let total = candidate.replacement_text.chars().count();
    if !partial_accept || query.mode != SuggestionQueryMode::Inline {
        return total;
    }
    let typed_length = candidate
        .replacement_range
        .end
        .saturating_sub(candidate.replacement_range.start);
    candidate
        .accept_boundaries
        .iter()
        .copied()
        .filter(|boundary| {
            *boundary > typed_length
                && *boundary < total
                && candidate
                    .replacement_text
                    .grapheme_indices(true)
                    .any(|(offset, _)| {
                        candidate.replacement_text[..offset].chars().count() == *boundary
                    })
                && !ends_with_unpaired_escape(&candidate.replacement_text, *boundary)
        })
        .min()
        .unwrap_or(total)
}

/// Backslashes in the Shell path and PowerShell backticks may cause issues with the interpretation of subsequent characters. They cannot be added separately.
fn ends_with_unpaired_escape(text: &str, boundary: usize) -> bool {
    let prefix = text.chars().take(boundary).collect::<Vec<_>>();
    let Some(&last) = prefix.last() else {
        return false;
    };
    matches!(last, '\\' | '`')
        && prefix
            .iter()
            .rev()
            .take_while(|character| **character == last)
            .count()
            % 2
            == 1
}

/// Only a post-event with the specified suffix is generated. The cursor is not moved, no content is deleted, and no commands are executed implicitly.
fn build_edit_plan(
    query: &TerminalSuggestionQuery,
    candidate: &CommandSuggestionCandidate,
    replacement_text: &str,
) -> Option<(String, usize, Vec<TerminalInputEvent>)> {
    let start = candidate.replacement_range.start;
    let end = candidate.replacement_range.end;
    if start > end || !valid_input(&query.input, query.cursor) {
        return None;
    }
    if candidate.activation == CommandSuggestionActivation::OpenSnippetPanel {
        return Some((query.input.clone(), query.cursor, Vec::new()));
    }
    appendable_suffix(candidate, query)?;
    let typed = query.input.chars().skip(start).collect::<String>();
    let suffix = replacement_text
        .strip_prefix(&typed)
        .filter(|text| !text.is_empty())?;
    let mut updated = query.input.clone();
    updated.push_str(suffix);
    let cursor_after = query.cursor + suffix.chars().count();
    if !valid_input(&updated, cursor_after) {
        return None;
    }
    Some((
        updated,
        cursor_after,
        vec![TerminalInputEvent::Paste(suffix.to_owned())],
    ))
}

/// A blank line projection is initialized through a trusted context; the session target is still independently held by the binding.
fn empty_projection(
    binding: UiSessionBinding,
    version: TerminalCommandContextVersion,
) -> Projection {
    Projection {
        binding,
        version,
        input: String::new(),
        cursor: 0,
        mode: SuggestionQueryMode::Inline,
    }
}

/// It only simulates text insertion, cursor movement, and deletion operations that can be accurately restored from the submitted UI events.
fn edit_projection(
    input: &str,
    cursor: usize,
    event: &TerminalInputEvent,
) -> ProjectionInputUpdate {
    match event {
        TerminalInputEvent::Text(text) | TerminalInputEvent::Paste(text) => {
            insert_projection_text(input, cursor, text)
        }
        TerminalInputEvent::KeyWithText { event, text, .. }
            if event.phase != KeyPhase::Release
                && !event.modifiers.control
                && !event.modifiers.alt
                && !event.modifiers.super_key =>
        {
            insert_projection_text(input, cursor, text)
        }
        TerminalInputEvent::KeyWithText { event, .. } if event.phase == KeyPhase::Release => {
            ProjectionInputUpdate::NoChange
        }
        TerminalInputEvent::Key(key) if key.phase == KeyPhase::Release => {
            ProjectionInputUpdate::NoChange
        }
        TerminalInputEvent::Key(key) if key.modifiers != InputModifiers::default() => {
            ProjectionInputUpdate::Invalid
        }
        TerminalInputEvent::Key(key) => {
            let mut characters = input.chars().collect::<Vec<_>>();
            if cursor > characters.len() {
                return ProjectionInputUpdate::Invalid;
            }
            let next_cursor = match key.key {
                // The “Character” field contains no text that has been submitted yet. Therefore, it’s not possible to establish a direct correlation between this field and any subsequent IME/text events.
                TerminalKey::Character(_) => return ProjectionInputUpdate::Invalid,
                TerminalKey::Backspace => {
                    if cursor > 0 {
                        characters.remove(cursor - 1);
                    }
                    cursor.saturating_sub(1)
                }
                TerminalKey::Delete => {
                    if cursor < characters.len() {
                        characters.remove(cursor);
                    }
                    cursor
                }
                TerminalKey::Left => cursor.saturating_sub(1),
                TerminalKey::Right => cursor.saturating_add(1).min(characters.len()),
                TerminalKey::Home => 0,
                TerminalKey::End => characters.len(),
                TerminalKey::Enter
                | TerminalKey::Tab
                | TerminalKey::Escape
                | TerminalKey::BackTab
                | TerminalKey::Up
                | TerminalKey::Down
                | TerminalKey::Insert
                | TerminalKey::PageUp
                | TerminalKey::PageDown
                | TerminalKey::Function(_) => return ProjectionInputUpdate::Invalid,
            };
            let updated = characters.into_iter().collect::<String>();
            if valid_input(&updated, next_cursor) {
                ProjectionInputUpdate::Updated(updated, next_cursor)
            } else {
                ProjectionInputUpdate::Invalid
            }
        }
        TerminalInputEvent::KeyWithText { .. }
        | TerminalInputEvent::Mouse(_)
        | TerminalInputEvent::Wheel { .. }
        | TerminalInputEvent::Focus(_) => ProjectionInputUpdate::Invalid,
    }
}

/// Inserts explicit text into the Unicode scalar cursor; overly long or control characters immediately cause the projection to become invalid.
fn insert_projection_text(input: &str, cursor: usize, text: &str) -> ProjectionInputUpdate {
    if text.is_empty() {
        return ProjectionInputUpdate::NoChange;
    }
    let mut characters = input.chars().collect::<Vec<_>>();
    if cursor > characters.len() || text.chars().any(char::is_control) {
        return ProjectionInputUpdate::Invalid;
    }
    let inserted_characters = text.chars().count();
    characters.splice(cursor..cursor, text.chars());
    let updated = characters.into_iter().collect::<String>();
    let next_cursor = cursor.saturating_add(inserted_characters);
    if valid_input(&updated, next_cursor) {
        ProjectionInputUpdate::Updated(updated, next_cursor)
    } else {
        ProjectionInputUpdate::Invalid
    }
}

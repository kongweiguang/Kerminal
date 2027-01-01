//! The editor uses the same bounded matcher and index for finding and replacing elements.
//!
//! @author kongweiguang

use std::ops::Range;

use kerminal_core::model::files::editor::MAX_EDITOR_BYTES;
use regex::{Captures, Regex, RegexBuilder};
use tokio_util::sync::CancellationToken;

/// Search options that are visible to users. Pure value types make it easy to reuse the same rules when there are changes in input values.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct EditorSearchOptions {
    pub(super) match_case: bool,
    pub(super) whole_word: bool,
    pub(super) regex: bool,
}

/// Use orthogonal switches for the search bar, to avoid duplicate maintenance of options and semantic updates for each control.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum EditorSearchOption {
    MatchCase,
    WholeWord,
    Regex,
}

/// The compiled, immutable matcher for search terms is used for searching, current replacement, and full replacement operations.
#[derive(Clone, Debug)]
pub(super) struct EditorSearchMatcher {
    regex: Regex,
    expand_captures: bool,
}

/// The search results only include a limited number of matching points and locations. However, the overall accuracy of the matches remains high.
#[derive(Clone, Debug, Default)]
pub(super) struct EditorSearchIndex {
    total_matches: usize,
    highlights: Vec<Range<usize>>,
    checkpoints: Vec<SearchCheckpoint>,
}

/// Sparse checkpoint records include the matching sequence numbers and the subsequent scanning locations, which are used for re-scans at appropriate times during navigation from a distance.
#[derive(Clone, Debug)]
struct SearchCheckpoint {
    match_index: usize,
    range: Range<usize>,
    next_offset: Option<usize>,
    last_match_end: Option<usize>,
}

/// The background scanning will only cancel the collaboration. The captured invariant errors will not be disguised as zero matches.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SearchWorkError {
    Cancelled,
    InvalidCapture,
    InvalidPattern(String),
    ReplacementLimitExceeded,
    OutputAllocationFailed,
}

/// It accepts the results of the regex iteration and its subsequent state, thereby enabling the reproduction of the empty matching rules defined by regex::captures_iter.
struct SearchStep {
    range: Range<usize>,
    next_offset: Option<usize>,
    last_match_end: Option<usize>,
}

/// The syntax for referencing capture groups in regular expression templates is consistent with that of the expander in the regex crate.
enum CaptureReference<'a> {
    Index(usize),
    Name(&'a str),
}

const SEARCH_HIGHLIGHT_LIMIT: usize = 256;
const SEARCH_CHECKPOINT_INTERVAL: usize = 1024;
const SEARCH_CHECKPOINT_LIMIT: usize = 16_384;

impl EditorSearchMatcher {
    /// Enable the one-time compilation option at the editor’s boundaries, ensuring that both navigation and replacement operations do not interpret the search syntax separately.
    pub(super) fn compile(
        query: &str,
        options: EditorSearchOptions,
    ) -> Result<Option<Self>, SearchWorkError> {
        if query.is_empty() {
            return Ok(None);
        }

        let expression = if options.regex {
            query.to_owned()
        } else {
            regex::escape(query)
        };
        let expression = if options.whole_word {
            format!(r"\b(?:{expression})\b")
        } else {
            expression
        };
        let regex = RegexBuilder::new(&expression)
            .case_insensitive(!options.match_case)
            .unicode(true)
            .build()
            .map_err(|error| SearchWorkError::InvalidPattern(error.to_string()))?;

        Ok(Some(Self {
            regex,
            expand_captures: options.regex,
        }))
    }

    /// In the background, the total number of matchers is counted. At the same time, the size of the decorations and index space is limited to a sparse upper bound related to the document size.
    ///
    /// @author kongweiguang
    pub(super) fn scan(
        &self,
        text: &str,
        cancellation: &CancellationToken,
    ) -> Result<EditorSearchIndex, SearchWorkError> {
        let mut index = EditorSearchIndex {
            total_matches: 0,
            highlights: Vec::with_capacity(SEARCH_HIGHLIGHT_LIMIT),
            checkpoints: Vec::new(),
        };
        let mut next_offset = Some(0);
        let mut last_match_end = None;

        while let Some(offset) = next_offset {
            if cancellation.is_cancelled() {
                return Err(SearchWorkError::Cancelled);
            }
            let Some(step) = self.next_match(text, offset, last_match_end, cancellation)? else {
                break;
            };

            if index.highlights.len() < SEARCH_HIGHLIGHT_LIMIT {
                index.highlights.push(step.range.clone());
            }
            if index
                .total_matches
                .is_multiple_of(SEARCH_CHECKPOINT_INTERVAL)
                && index.checkpoints.len() < SEARCH_CHECKPOINT_LIMIT
            {
                index.checkpoints.push(SearchCheckpoint {
                    match_index: index.total_matches,
                    range: step.range,
                    next_offset: step.next_offset,
                    last_match_end: step.last_match_end,
                });
            }
            index.total_matches += 1;
            next_offset = step.next_offset;
            last_match_end = step.last_match_end;
        }

        Ok(index)
    }

    /// Parses a match from the most recent sparse checkpoints, retaining the semantic information of regular anchors while not requiring the storage of full range data.
    pub(super) fn resolve_range_at(
        &self,
        text: &str,
        index: &EditorSearchIndex,
        target_match: usize,
        cancellation: &CancellationToken,
    ) -> Result<Option<Range<usize>>, SearchWorkError> {
        if target_match >= index.total_matches {
            return Ok(None);
        }
        let Some(checkpoint) = index
            .checkpoints
            .iter()
            .rev()
            .find(|checkpoint| checkpoint.match_index <= target_match)
        else {
            return Ok(None);
        };
        if checkpoint.match_index == target_match {
            return Ok(Some(checkpoint.range.clone()));
        }

        let Some(mut offset) = checkpoint.next_offset else {
            return Ok(None);
        };
        let mut last_match_end = checkpoint.last_match_end;
        let mut match_index = checkpoint.match_index + 1;
        while match_index <= target_match {
            if cancellation.is_cancelled() {
                return Err(SearchWorkError::Cancelled);
            }
            let Some(step) = self.next_match(text, offset, last_match_end, cancellation)? else {
                return Ok(None);
            };
            if match_index == target_match {
                return Ok(Some(step.range));
            }
            let Some(next_offset) = step.next_offset else {
                return Ok(None);
            };
            offset = next_offset;
            last_match_end = step.last_match_end;
            match_index += 1;
        }

        Ok(None)
    }

    /// Only the target range and regular expressions are checked in the background. The caller still needs to review the document generation before submitting the edit request.
    pub(super) fn replace_current(
        &self,
        text: &str,
        range: &Range<usize>,
        replacement: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, SearchWorkError> {
        self.replace_current_with_limit(text, range, replacement, cancellation, MAX_EDITOR_BYTES)
    }

    /// Use the same algorithm to calculate the optimal size for the document budget, enabling verification of the final text using small samples.
    fn replace_current_with_limit(
        &self,
        text: &str,
        range: &Range<usize>,
        replacement: &str,
        cancellation: &CancellationToken,
        max_bytes: usize,
    ) -> Result<Option<String>, SearchWorkError> {
        if cancellation.is_cancelled() {
            return Err(SearchWorkError::Cancelled);
        }
        if text.len() > max_bytes {
            return Err(SearchWorkError::ReplacementLimitExceeded);
        }
        let Some(captures) = self.regex.captures_at(text, range.start) else {
            return Ok(None);
        };
        let Some(matched) = captures.get(0) else {
            return Err(SearchWorkError::InvalidCapture);
        };
        if matched.start() != range.start || matched.end() != range.end {
            return Ok(None);
        }

        let preserved_bytes = text
            .len()
            .checked_sub(range.end.saturating_sub(range.start))
            .ok_or(SearchWorkError::InvalidCapture)?;
        let expansion_limit = max_bytes.saturating_sub(preserved_bytes);
        let mut output = String::new();
        self.expand_replacement_bounded(
            &captures,
            replacement,
            &mut output,
            expansion_limit,
            cancellation,
        )?;
        Ok(Some(output))
    }

    /// The complete text is generated in a streaming manner in the background, with the actual number of replacements being preserved. There is no need to store the range list or perform silent truncation during the replacement process.
    pub(super) fn replace_all(
        &self,
        text: &str,
        replacement: &str,
        cancellation: &CancellationToken,
    ) -> Result<(String, usize), SearchWorkError> {
        self.replace_all_with_limit(text, replacement, cancellation, MAX_EDITOR_BYTES)
    }

    /// Using a small budget as parameters for the production algorithm facilitates regression validation without requiring the creation of large inputs.
    fn replace_all_with_limit(
        &self,
        text: &str,
        replacement: &str,
        cancellation: &CancellationToken,
        max_bytes: usize,
    ) -> Result<(String, usize), SearchWorkError> {
        if text.len() > max_bytes {
            return Err(SearchWorkError::ReplacementLimitExceeded);
        }
        let mut output = String::new();
        let mut cursor = 0;
        let mut count = 0;

        for captures in self.regex.captures_iter(text) {
            if count % 128 == 0 && cancellation.is_cancelled() {
                return Err(SearchWorkError::Cancelled);
            }
            let Some(matched) = captures.get(0) else {
                return Err(SearchWorkError::InvalidCapture);
            };
            if matched.start() < cursor {
                continue;
            }
            append_bounded(&mut output, &text[cursor..matched.start()], max_bytes)?;
            self.expand_replacement_bounded(
                &captures,
                replacement,
                &mut output,
                max_bytes,
                cancellation,
            )?;
            cursor = matched.end();
            count += 1;
        }

        if cancellation.is_cancelled() {
            return Err(SearchWorkError::Cancelled);
        }
        append_bounded(&mut output, &text[cursor..], max_bytes)?;
        Ok((output, count))
    }

    /// Retry the matching process with the full context of the original text. Skipping the regex iterator will avoid any adjacent empty matches that might be suppressed.
    fn next_match(
        &self,
        text: &str,
        mut offset: usize,
        last_match_end: Option<usize>,
        cancellation: &CancellationToken,
    ) -> Result<Option<SearchStep>, SearchWorkError> {
        loop {
            if cancellation.is_cancelled() {
                return Err(SearchWorkError::Cancelled);
            }
            let Some(captures) = self.regex.captures_at(text, offset) else {
                return Ok(None);
            };
            let matched = captures.get(0).ok_or(SearchWorkError::InvalidCapture)?;
            let range = matched.start()..matched.end();

            if range.is_empty() && Some(range.end) == last_match_end {
                let Some(next_offset) = next_search_offset(text, &range) else {
                    return Ok(None);
                };
                offset = next_offset;
                continue;
            }

            return Ok(Some(SearchStep {
                next_offset: next_search_offset(text, &range),
                last_match_end: Some(range.end),
                range,
            }));
        }
    }

    /// First, accurately calculate the number of bytes that will be captured and expanded. Then, allocate space for the restricted target, thereby avoiding unnecessary allocation followed by inspections.
    fn expand_replacement_bounded(
        &self,
        captures: &Captures<'_>,
        replacement: &str,
        output: &mut String,
        limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<(), SearchWorkError> {
        if cancellation.is_cancelled() {
            return Err(SearchWorkError::Cancelled);
        }
        let remaining = limit
            .checked_sub(output.len())
            .ok_or(SearchWorkError::ReplacementLimitExceeded)?;
        let expanded_len =
            self.expanded_replacement_len(captures, replacement, remaining, cancellation)?;
        if cancellation.is_cancelled() {
            return Err(SearchWorkError::Cancelled);
        }
        output
            .try_reserve(expanded_len)
            .map_err(|_| SearchWorkError::OutputAllocationFailed)?;
        let original_len = output.len();
        if self.expand_captures {
            captures.expand(replacement, output);
        } else {
            output.push_str(replacement);
        }
        debug_assert_eq!(output.len() - original_len, expanded_len);
        Ok(())
    }

    /// The length calculation follows the same syntax as in regex’s replacement template, but no buffer is created for storing the expanded result.
    fn expanded_replacement_len(
        &self,
        captures: &Captures<'_>,
        replacement: &str,
        limit: usize,
        cancellation: &CancellationToken,
    ) -> Result<usize, SearchWorkError> {
        if !self.expand_captures {
            return bounded_length(0, replacement.len(), limit);
        }

        let mut length = 0;
        let mut cursor = 0;
        let bytes = replacement.as_bytes();
        while cursor < bytes.len() {
            if cursor % 4096 == 0 && cancellation.is_cancelled() {
                return Err(SearchWorkError::Cancelled);
            }
            let Some(relative_dollar) = bytes[cursor..].iter().position(|byte| *byte == b'$')
            else {
                return bounded_length(length, bytes.len() - cursor, limit);
            };
            let dollar = cursor + relative_dollar;
            length = bounded_length(length, dollar - cursor, limit)?;
            cursor = dollar;

            if bytes.get(cursor + 1) == Some(&b'$') {
                length = bounded_length(length, 1, limit)?;
                cursor += 2;
                continue;
            }

            let Some((reference, end)) = parse_capture_reference(replacement, cursor) else {
                length = bounded_length(length, 1, limit)?;
                cursor += 1;
                continue;
            };
            let value = match reference {
                CaptureReference::Index(index) => captures.get(index),
                CaptureReference::Name(name) => captures.name(name),
            };
            if let Some(value) = value {
                length = bounded_length(length, value.as_str().len(), limit)?;
            }
            cursor = end;
        }
        Ok(length)
    }
}

impl EditorSearchIndex {
    /// Return the actual total number of items in the document, to avoid falsely reporting a matching count when there is no overlap between the two sets.
    pub(super) fn total_matches(&self) -> usize {
        self.total_matches
    }

    /// Return to the bounded primary screen range; the current active item is added to the decorative collection by the workspace.
    pub(super) fn highlights(&self) -> &[Range<usize>] {
        &self.highlights
    }
}

/// Imitate the behavior of the regex find_iter function for handling zero-width matches in UTF-8 sequences. This helps prevent situations where anchor point queries get stuck at a single position.
fn next_search_offset(text: &str, range: &Range<usize>) -> Option<usize> {
    if range.start != range.end {
        return Some(range.end);
    }
    if range.end == text.len() {
        return None;
    }
    text.get(range.end..)?
        .chars()
        .next()
        .map(|character| range.end + character.len_utf8())
}

/// Parse the reference using the `$name` and `${name}` from the regex crate, as well as numerical groups and escaped dollar symbols for syntax processing.
fn parse_capture_reference(
    replacement: &str,
    dollar: usize,
) -> Option<(CaptureReference<'_>, usize)> {
    let bytes = replacement.as_bytes();
    if bytes.get(dollar) != Some(&b'$') || dollar + 1 >= bytes.len() {
        return None;
    }
    let start = dollar + 1;
    let (reference_start, reference_end, end) = if bytes.get(start) == Some(&b'{') {
        let reference_start = start + 1;
        let relative_end = bytes[reference_start..]
            .iter()
            .position(|byte| *byte == b'}')?;
        let reference_end = reference_start + relative_end;
        (reference_start, reference_end, reference_end + 1)
    } else {
        let mut reference_end = start;
        while bytes
            .get(reference_end)
            .is_some_and(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'_'))
        {
            reference_end += 1;
        }
        if reference_end == start {
            return None;
        }
        (start, reference_end, reference_end)
    };
    let value = &replacement[reference_start..reference_end];
    let reference = value
        .parse::<usize>()
        .map(CaptureReference::Index)
        .unwrap_or(CaptureReference::Name(value));
    Some((reference, end))
}

/// Check for length overflow, document limit issues, and failed recoverable allocation attempts before performing any push_str operations.
fn append_bounded(output: &mut String, value: &str, limit: usize) -> Result<(), SearchWorkError> {
    let new_length = bounded_length(output.len(), value.len(), limit)?;
    output
        .try_reserve(new_length - output.len())
        .map_err(|_| SearchWorkError::OutputAllocationFailed)?;
    output.push_str(value);
    Ok(())
}

/// Concentrate the verification of byte additions to prevent excessive data from being added to the target buffer during expansion or additional operations.
fn bounded_length(current: usize, addition: usize, limit: usize) -> Result<usize, SearchWorkError> {
    let length = current
        .checked_add(addition)
        .ok_or(SearchWorkError::ReplacementLimitExceeded)?;
    if length > limit {
        return Err(SearchWorkError::ReplacementLimitExceeded);
    }
    Ok(length)
}

#[cfg(test)]
#[path = "../../../tests/unit/editor_search_matcher.rs"]
mod tests;

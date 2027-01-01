//! The form list uses reversible text representation; quotes are used only to separate special values. Backslashes remain unchanged in their literal meaning.
//!
//! @author kongweiguang

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum ListSeparator {
    Lines,
    Commas,
}

impl ListSeparator {
    /// Parameters should be entered line by line, with empty entries retained as such. Labeling should follow the convention of being separated by commas, and any extra spaces should be ignored.
    fn character(self) -> char {
        match self {
            Self::Lines => '\n',
            Self::Commas => ',',
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct ListTextError;

/// For special items, use CSV-style double quotes. Avoid using backslashes as escape characters, to prevent Windows paths from being treated as control characters.
pub(super) fn format_list(values: &[String], separator: ListSeparator) -> String {
    values
        .iter()
        .map(|value| {
            if value.is_empty()
                || value.contains(['"', '\r', '\n', separator.character()])
                || (separator == ListSeparator::Commas && value.trim() != value)
            {
                format!("\"{}\"", value.replace('"', "\"\""))
            } else {
                value.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(match separator {
            ListSeparator::Lines => "\n",
            ListSeparator::Commas => ", ",
        })
}

/// Empty text represents zero items. `""` specifically indicates an empty item. Submissions will be rejected if the format is incorrect. Do not attempt to modify or damage the original configuration.
pub(super) fn parse_list(
    source: &str,
    separator: ListSeparator,
) -> Result<Vec<String>, ListTextError> {
    if source.is_empty() {
        return Ok(Vec::new());
    }
    let delimiter = separator.character();
    let mut remaining = source;
    let mut values = Vec::new();
    loop {
        if separator == ListSeparator::Commas {
            remaining = remaining.trim_start_matches([' ', '\t']);
        }
        let value;
        let is_quoted = remaining.starts_with('"');
        if let Some(quoted) = remaining.strip_prefix('"') {
            let mut content = String::new();
            let mut chars = quoted.char_indices().peekable();
            let end = loop {
                match chars.next() {
                    Some((_, '"')) if chars.peek().is_some_and(|(_, ch)| *ch == '"') => {
                        chars.next();
                        content.push('"');
                    }
                    Some((offset, '"')) => break offset + 1,
                    Some((_, ch)) => content.push(ch),
                    None => return Err(ListTextError),
                }
            };
            remaining = quoted[end..].trim_start_matches([' ', '\t']);
            if separator == ListSeparator::Lines && remaining.starts_with("\r\n") {
                remaining = &remaining[1..];
            }
            if !remaining.is_empty() && !remaining.starts_with(delimiter) {
                return Err(ListTextError);
            }
            value = content;
        } else {
            let end = remaining.find(delimiter).unwrap_or(remaining.len());
            let mut content = &remaining[..end];
            if separator == ListSeparator::Commas {
                content = content.trim();
            } else if end < remaining.len() {
                content = content.strip_suffix('\r').unwrap_or(content);
            }
            value = content.to_owned();
            remaining = &remaining[end..];
        }
        if separator == ListSeparator::Lines || is_quoted || !value.is_empty() {
            values.push(value);
        }
        if remaining.is_empty() {
            return Ok(values);
        }
        remaining = &remaining[delimiter.len_utf8()..];
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/connections_editor_text.rs"]
mod tests;

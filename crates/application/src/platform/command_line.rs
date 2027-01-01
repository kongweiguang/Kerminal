//! Do not perform tokenization of shell command strings, allowing use cases that require maintaining the original command format to reuse these strings.
//!
//! @author kongweiguang

/// The types of errors encountered during word segmentation are kept limited. The caller can use their own business context to interpret the error messages appropriately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandLineParseError {
    UnclosedQuote,
}

/// Generate the argv according to the quotation marks. Do not expand variables, do not perform command substitution, and do not call the system shell.
pub(crate) fn split_command_line(command: &str) -> Result<Vec<String>, CommandLineParseError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut token_started = false;
    let mut characters = command.chars().peekable();

    while let Some(character) = characters.next() {
        if character == '\\' {
            if characters.peek().is_some_and(|next| {
                *next == '\\' || Some(*next) == quote || *next == '\'' || *next == '"'
            }) {
                if let Some(escaped) = characters.next() {
                    current.push(escaped);
                }
            } else {
                current.push(character);
            }
            token_started = true;
        } else if let Some(active_quote) = quote {
            if character == active_quote {
                quote = None;
            } else {
                current.push(character);
            }
            token_started = true;
        } else if character == '\'' || character == '"' {
            quote = Some(character);
            token_started = true;
        } else if character.is_whitespace() {
            if token_started {
                tokens.push(std::mem::take(&mut current));
                token_started = false;
            }
        } else {
            current.push(character);
            token_started = true;
        }
    }

    if quote.is_some() {
        return Err(CommandLineParseError::UnclosedQuote);
    }
    if token_started {
        tokens.push(current);
    }
    Ok(tokens)
}

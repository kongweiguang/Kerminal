//! OSC 8 external-link protocol allowlist; terminal content never gains direct file, application, or script execution access.
//!
//! @author kongweiguang

use url::Url;

const MAX_TERMINAL_LINK_BYTES: usize = 4096;

/// Only verified HTTP(S) links may enter the desktop external-open API.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SafeTerminalLink(String);

impl SafeTerminalLink {
    /// Returns the normalized URI for the host OS opener; construction is only possible through the allowlist validation function.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes a verified link and hands it to the host without creating extra URI wrappers or re-parsing.
    pub fn into_string(self) -> String {
        self.0
    }
}

/// Stable rejection reasons for external terminal-content links, carrying neither the raw URI nor any sensitive information it may contain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalLinkError {
    TooLong,
    ForbiddenCharacters,
    InvalidUri,
    UnsupportedScheme,
    MissingHost,
    UserInfo,
}

/// Normalizes OSC 8 content with the standard URL parser and accepts only credential-less http/https host links.
pub fn validate_terminal_link(raw_uri: &str) -> Result<SafeTerminalLink, TerminalLinkError> {
    if raw_uri.len() > MAX_TERMINAL_LINK_BYTES {
        return Err(TerminalLinkError::TooLong);
    }
    if raw_uri
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
        || raw_uri.contains('\\')
    {
        return Err(TerminalLinkError::ForbiddenCharacters);
    }

    let parsed = Url::parse(raw_uri).map_err(|_| TerminalLinkError::InvalidUri)?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(TerminalLinkError::UnsupportedScheme);
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(TerminalLinkError::MissingHost);
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || has_user_info(raw_uri) {
        return Err(TerminalLinkError::UserInfo);
    }
    Ok(SafeTerminalLink(parsed.to_string()))
}

/// Rejects any @ in the authority, including empty-username forms, so normalization by the URL parser cannot silently drop the hint.
fn has_user_info(raw_uri: &str) -> bool {
    let Some((_, authority)) = raw_uri.split_once("://") else {
        return false;
    };
    let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
    authority.contains('@')
}

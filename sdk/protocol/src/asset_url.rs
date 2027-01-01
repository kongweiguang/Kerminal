//! Pure syntactic contract for plugin asset URLs: shares the same entry as the installer network
//! boundary and can be reused offline by the marketplace registration side.
//!
//! This only judges "raw text matches parse result, unambiguous, no credential leak surface", and
//! does not involve DNS, address classification, redirect policy, or network access; those remain
//! the transport layer's job in `installer/network.rs`. The judgment is based on the workspace's
//! locked `url` 2.5.8 (including its IDNA/ICU adaptation), the single source of the host's actual
//! connection semantics.
//!
//! @author kongweiguang

use url::Url;

/// URL syntax rejection reason; messages are source constants that do not interpolate raw input,
/// avoiding leaking query or credentials.
///
/// The discriminant enum lets the installer map existing error semantics and lets CLI and
/// marketplace tests distinguish failure categories, rather than merging all failures into one
/// generic error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssetUrlRejection {
    /// Raw text structural ambiguity or parse failure: control characters, backslashes, leading or
    /// trailing spaces, excess-slash authority, absolute http(s) lacking authority, etc.
    Malformed,
    /// The scheme is not http/https.
    UnsupportedScheme,
    /// Missing host, or a non-default port missing so the connection port cannot be determined.
    MissingHost,
    /// userinfo appears in the authority (including empty userinfo dropped after parsing, e.g.
    /// `http://@host/`).
    UserInfo,
    /// A fragment is present.
    Fragment,
    /// Port is 0; the parser accepts it but there is no connectable target, so registration and
    /// download should fail closed.
    ZeroPort,
}

impl AssetUrlRejection {
    /// Fixed Chinese message; describes only the rejection rule and echoes no part of the URL.
    pub fn describe(self) -> &'static str {
        match self {
            Self::Malformed => "格式无效",
            Self::UnsupportedScheme => "协议不受支持",
            Self::MissingHost => "缺少主机",
            Self::UserInfo => "包含用户信息",
            Self::Fragment => "包含片段",
            Self::ZeroPort => "端口为 0",
        }
    }
}

impl std::fmt::Display for AssetUrlRejection {
    /// Display likewise outputs only the fixed message; callers cannot reconstruct the rejected URL
    /// from the error text.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.describe())
    }
}

/// Validate an absolute asset URL: raw text structure and parse result must match unambiguously;
/// returns the WHATWG parse product.
///
/// Allows HTTP(S), public/LAN/loopback hosts, IPv4/IPv6 literals, non-default ports, valid Unicode
/// IDN raw text, and any path/query; rejects userinfo (including empty userinfo), fragment, control
/// characters, backslashes, leading/trailing spaces, ambiguous authority, and port 0. Allowed
/// address categories, DNS, redirects, and other transport-layer policies are outside this
/// contract.
pub fn validate_asset_url(value: &str) -> Result<Url, AssetUrlRejection> {
    check_raw_reference(value)?;
    let url = Url::parse(value).map_err(|_| AssetUrlRejection::Malformed)?;
    validate_parsed_url(url)
}

/// Validate a redirect `Location` raw text and resolve it against the current URL, rejecting the
/// same ambiguities as absolute addresses.
///
/// Relative paths, network-path references (`//host/path`), and same-document queries (`?x=y`) are
/// resolved by WHATWG join rules; before join, the same authority check as absolute URLs is run on
/// the Location raw text, because empty userinfo such as `//@host/` would be silently dropped
/// after join. The parsed target then goes through unified validation, ensuring every hop uses the
/// same entry as the initial address.
pub fn validate_redirect_target(current: &Url, location: &str) -> Result<Url, AssetUrlRejection> {
    check_raw_reference(location)?;
    let next = current
        .join(location)
        .map_err(|_| AssetUrlRejection::Malformed)?;
    validate_parsed_url(next)
}

/// Check raw text structure before WHATWG parsing, covering ambiguities the parser would silently
/// repair or drop.
///
/// The locked url 2.5.8 can recover-parse `https:///host` into `https://host`, and drops empty
/// userinfo of `http://@host/` and `http://:@host/` during serialization; checking only the parsed
/// `username()`/`password()` cannot discover the raw text. Here only the authority fragment is
/// scanned, not restricting a legitimate `@` in path/query, nor rejecting Unicode paths or
/// normalizable IDN hosts.
fn check_raw_reference(value: &str) -> Result<(), AssetUrlRejection> {
    // Leading/trailing spaces are trimmed by the parser; control characters in path/query/fragment
    // may be ignored or re-encoded; backslashes equal slashes in special schemes. All of these make
    // the signed raw text and the connection target diverge, so reject conservatively per
    // fail-closed. Middle spaces are percent-encoded consistently and are not rejected.
    if value.trim_matches(' ').len() != value.len()
        || value.chars().any(char::is_control)
        || value.contains('\\')
    {
        return Err(AssetUrlRejection::Malformed);
    }
    if raw_authority(value)?.is_some_and(|authority| authority.contains('@')) {
        return Err(AssetUrlRejection::UserInfo);
    }
    Ok(())
}

/// Extract only the authority fragment of an absolute http(s) or `//` network-path reference.
///
/// Other schemes are left to parsed-scheme validation to report `UnsupportedScheme` uniformly;
/// an ordinary relative path has no authority and returns `None`, avoiding misjudging a `@` or `:`
/// in path/query as credentials.
fn raw_authority(value: &str) -> Result<Option<&str>, AssetUrlRejection> {
    let (scheme, rest) = match split_scheme(value) {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, value),
    };
    if scheme.is_some_and(|scheme| {
        !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https")
    }) {
        return Ok(None);
    }
    let Some(after) = rest.strip_prefix("//") else {
        // An absolute http(s) missing `//` (e.g. `https:/host`) means the author's intent diverges
        // from the actual authority, so reject; an ordinary relative path `/path` has no authority
        // and stays usable.
        return if scheme.is_some() {
            Err(AssetUrlRejection::Malformed)
        } else {
            Ok(None)
        };
    };
    if after.starts_with('/') {
        // `https:////host` and relative `///host` would be folded by the parser into a single
        // authority; reject the ambiguous form.
        return Err(AssetUrlRejection::Malformed);
    }
    Ok(Some(
        after.split(['/', '?', '#']).next().unwrap_or_default(),
    ))
}

/// Recognize the scheme prefix per RFC 3986 syntax, avoiding mistaking a `:` in path/query for a
/// scheme.
fn split_scheme(value: &str) -> Option<(&str, &str)> {
    let colon = value.find(':')?;
    let scheme = &value[..colon];
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    chars
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        .then_some((scheme, &value[colon + 1..]))
}

/// Unified validation of a parsed URL: the absolute address and every hop Location must go through
/// the same entry.
///
/// Port 0 is rejected here rather than relying on the transport layer, because the marketplace
/// registration side has no transport layer to fall back on; both ends share the same fail-closed
/// semantics.
fn validate_parsed_url(url: Url) -> Result<Url, AssetUrlRejection> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(AssetUrlRejection::UnsupportedScheme);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AssetUrlRejection::UserInfo);
    }
    if url.fragment().is_some() {
        return Err(AssetUrlRejection::Fragment);
    }
    if url.host().is_none() {
        return Err(AssetUrlRejection::MissingHost);
    }
    if url.port_or_known_default() == Some(0) {
        return Err(AssetUrlRejection::ZeroPort);
    }
    Ok(url)
}

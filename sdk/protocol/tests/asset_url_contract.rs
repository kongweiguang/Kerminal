//! Discriminative regression for the asset URL syntax contract; the samples also serve as golden
//! inputs for the CLI side.
//!
//! The ACCEPTED/REJECTED lists in this file stay verbatim identical to
//! `sdk/cli/tests/asset_url.rs`; when either side adjusts samples, the other side must be updated
//! in sync, ensuring the parser, installer network adapter, and CLI reach the same conclusion for
//! the same input. This only covers pure syntax: address classification, DNS, and redirect policy
//! are handled by `crates/kerminal-plugin-host/tests/unit/plugin_install_network.rs`.
//!
//! @author kongweiguang

use kerminal_plugin_protocol::{AssetUrlRejection, validate_asset_url, validate_redirect_target};
use url::Url;

/// Inputs that must be accepted: valid HTTP(S), public/LAN/loopback, IPv4/IPv6, non-default ports,
/// Unicode IDN raw text and A-labels (including the host-verified `xn--2ba`), valid path/query.
const ACCEPTED: &[&str] = &[
    "https://example.com/asset",
    "http://example.com/asset?version=1&mirror=cn",
    "https://example.com/@user/asset",
    "https://example.com/a?x=@y&mirror=cn",
    "https://example.com/路径@名/asset",
    "https://example.com/a b/asset",
    "http://127.0.0.1:8080/asset",
    "http://10.0.0.5/asset",
    "https://[::1]:8443/asset?mirror=cn",
    "https://[2001:db8::1]:8443/asset",
    "https://example.com:8443/asset",
    "HTTPS://EXAMPLE.COM/asset",
    "https://例子.测试/asset",
    "https://xn--2ba.tv/asset",
    "https://xn--fsq.tv/path",
    "http://lan-host.local/asset",
];

/// Inputs that must be rejected and the expected reason: ambiguous authority, empty/non-empty
/// userinfo, fragment, control characters, backslashes, leading/trailing spaces, non-HTTP(S),
/// missing host, and port 0.
const REJECTED: &[(&str, AssetUrlRejection)] = &[
    (
        "ftp://example.com/asset",
        AssetUrlRejection::UnsupportedScheme,
    ),
    (
        "data:text/plain,asset",
        AssetUrlRejection::UnsupportedScheme,
    ),
    (
        "https://user:pass@example.com/asset",
        AssetUrlRejection::UserInfo,
    ),
    (
        "https://user@example.com/asset",
        AssetUrlRejection::UserInfo,
    ),
    ("http://@emptyuser.com/asset", AssetUrlRejection::UserInfo),
    ("http://:@emptypass.com/asset", AssetUrlRejection::UserInfo),
    (
        "http://user:@host.example/asset",
        AssetUrlRejection::UserInfo,
    ),
    (
        "http://:pass@host.example/asset",
        AssetUrlRejection::UserInfo,
    ),
    ("https://@/asset", AssetUrlRejection::UserInfo),
    (
        "https://example.com/asset#fragment",
        AssetUrlRejection::Fragment,
    ),
    ("", AssetUrlRejection::Malformed),
    ("https:///missing", AssetUrlRejection::Malformed),
    ("https:////example.com/asset", AssetUrlRejection::Malformed),
    ("https:/example.com/asset", AssetUrlRejection::Malformed),
    ("http:example.com/asset", AssetUrlRejection::Malformed),
    ("http:", AssetUrlRejection::Malformed),
    ("https://example.com/a\tb", AssetUrlRejection::Malformed),
    (" https://example.com/asset", AssetUrlRejection::Malformed),
    ("https://example.com/asset ", AssetUrlRejection::Malformed),
    (
        "https://exa\u{7f}mple.com/asset",
        AssetUrlRejection::Malformed,
    ),
    ("https://example.com/a\\b", AssetUrlRejection::Malformed),
    ("https://example.com\\asset", AssetUrlRejection::Malformed),
    ("http://example.com:0/asset", AssetUrlRejection::ZeroPort),
    ("https://example.com:0/asset", AssetUrlRejection::ZeroPort),
];

#[test]
/// The accepted list all passes, and IDN raw text normalizes to A-labels per the url crate's IDNA.
fn accepted_samples_pass_and_idn_normalizes() {
    for value in ACCEPTED {
        let url = validate_asset_url(value).unwrap_or_else(|reason| {
            panic!("expected acceptance: {value} got {}", reason.describe())
        });
        assert_eq!(
            url.scheme(),
            match value
                .split(':')
                .next()
                .unwrap()
                .to_ascii_lowercase()
                .as_str()
            {
                "http" => "http",
                _ => "https",
            }
        );
    }
    let idn = validate_asset_url("https://例子.测试/asset").expect("idn");
    assert!(idn.host_str().is_some_and(|host| host.starts_with("xn--")));
    // Host-verified A-label: url 2.5.8's idna 1.1.0 accepts xn--2ba (decodes to ¿).
    let a_label = validate_asset_url("https://xn--2ba.tv/asset").expect("a-label");
    assert_eq!(a_label.host_str(), Some("xn--2ba.tv"));
}

#[test]
/// The rejected list gives the exact reason per entry; error text contains only fixed rules and
/// echoes no part of the input.
///
/// `contains("")` on an empty input is always true and cannot be used to judge leaks: for empty
/// samples, assert the fixed message is non-empty and is the classification constant; non-empty
/// samples still strictly check the raw text does not appear.
fn rejected_samples_fail_with_exact_reason_and_no_echo() {
    for (value, expected) in REJECTED {
        let reason = validate_asset_url(value).expect_err(&format!("expected rejection: {value}"));
        assert_eq!(&reason, expected, "{value}");
        let rendered = reason.to_string();
        assert!(!rendered.is_empty(), "rejection text must not be empty");
        assert_eq!(rendered, expected.describe(), "text must stay constant");
        if !value.is_empty() {
            assert!(
                !rendered.contains(value),
                "error must not echo input: {value}"
            );
        }
    }
}

#[test]
/// Redirect Location and absolute addresses share the same syntax judgment; relative paths and
/// network-path references remain usable.
fn redirect_targets_share_the_same_contract() {
    let current = Url::parse("https://public.example/asset").expect("base");
    // Ordinary relative paths, paths/queries containing @, same-document queries, and safe
    // network-path references.
    assert_eq!(
        validate_redirect_target(&current, "/next")
            .expect("relative")
            .as_str(),
        "https://public.example/next"
    );
    assert_eq!(
        validate_redirect_target(&current, "/@user/asset")
            .expect("at path")
            .as_str(),
        "https://public.example/@user/asset"
    );
    assert_eq!(
        validate_redirect_target(&current, "?token=@value")
            .expect("query")
            .as_str(),
        "https://public.example/asset?token=@value"
    );
    assert_eq!(
        validate_redirect_target(&current, "//cdn.example/asset")
            .expect("network path")
            .as_str(),
        "https://cdn.example/asset"
    );

    // Ambiguity and credential raw text are rejected before join: empty userinfo would be silently
    // dropped by join.
    for location in [
        "//@host/path",
        "//:@host/path",
        "///host/path",
        "//host\\path",
        "#fragment",
        "http:///missing",
        "http://user:pass@public.example/asset",
    ] {
        assert!(
            validate_redirect_target(&current, location).is_err(),
            "{location}"
        );
    }
}

#[test]
/// A relative Location inherits the base's scheme and host; the base itself must first pass asset
/// validation.
fn redirect_base_must_be_valid_and_relative_inherits_scheme() {
    let base = validate_asset_url("https://mirror.example:8443/a").expect("base");
    let next = validate_redirect_target(&base, "b").expect("relative join");
    assert_eq!(next.as_str(), "https://mirror.example:8443/b");
}

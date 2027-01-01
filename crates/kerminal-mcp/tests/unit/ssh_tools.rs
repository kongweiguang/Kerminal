//! Private unit tests for ssh_tools.
//
// @author kongweiguang

use super::{
    HostSelector, StreamCapture, normalize_script, proxy_environment, redact_summary_sample,
};

/// Ensure input preserves original shell script semantics, normalized only before the remote
/// explicitly recognizes environment fields.
#[test]
fn normalizes_script_line_endings_and_rejects_empty_or_nul() {
    assert_eq!(
        normalize_script("  printf 'a'\r\n  ").unwrap(),
        "printf 'a'\n"
    );
    assert!(normalize_script(" \r\n ").is_err());
    assert!(normalize_script("echo\0x").is_err());
}

/// Ensure the proxy URL only goes into legacy-compatible environment variables, and the SOCKS
/// protocol does not rewrite the SSH route.
#[test]
fn proxy_environment_matches_legacy_protocol_mapping() {
    let http = proxy_environment(Some("http://user:pass@proxy.example:8080"), None).unwrap();
    assert_eq!(
        http.get("HTTP_PROXY").unwrap(),
        "http://user:pass@proxy.example:8080"
    );
    assert_eq!(
        http.get("https_proxy").unwrap(),
        "http://user:pass@proxy.example:8080"
    );
    assert_eq!(http.get("NO_PROXY").unwrap(), "localhost,127.0.0.1");
    let socks = proxy_environment(Some("socks5h://proxy.example:1080"), None).unwrap();
    assert_eq!(
        socks.get("ALL_PROXY").unwrap(),
        "socks5h://proxy.example:1080"
    );
    assert!(proxy_environment(Some("file:///tmp/proxy"), None).is_err());
    assert!(proxy_environment(Some("http://proxy\nexport X=1"), None).is_err());
}

/// Verify each output stream independently bounds its cache and keeps counting, ensuring event
/// consumption does not stop at the truncation point.
#[test]
fn capture_is_bounded_and_reports_truncation() {
    let mut capture = StreamCapture::new(3);
    capture.push(b"ab");
    capture.push(b"cdef");
    assert_eq!(capture.text(), "abc");
    assert_eq!(capture.captured_bytes(), 3);
    assert!(capture.truncated());
}

/// Confirm an empty selector does not misselect, and the later resolver can explicitly return
/// missingTarget.
#[test]
fn empty_selector_is_rejected_and_defaults_are_empty() {
    let selector = HostSelector::default();
    assert!(!selector.has_any());
}

/// The merged command entry must accept both legacy hostId requests and name lookup, without
/// expanding to accept connection passwords.
#[test]
fn unified_command_accepts_both_selectors_and_rejects_inline_credentials() {
    let direct: super::ResolvedCommandArgs = serde_json::from_value(serde_json::json!({
        "hostId":"saved:fixture", "command":"pwd"
    }))
    .unwrap();
    assert_eq!(
        HostSelector::from_args(&direct).host_id.as_deref(),
        Some("saved:fixture")
    );
    let named: super::ResolvedCommandArgs = serde_json::from_value(serde_json::json!({
        "groupName":"测试", "name":"fixture", "command":"pwd"
    }))
    .unwrap();
    let selector = HostSelector::from_args(&named);
    assert!(selector.has_any());
    assert_eq!(selector.group_name.as_deref(), Some("测试"));
    assert_eq!(selector.name.as_deref(), Some("fixture"));
    assert!(
        serde_json::from_value::<super::ResolvedCommandArgs>(serde_json::json!({
            "hostId":"saved:fixture", "command":"pwd", "password":"forbidden"
        }))
        .is_err()
    );
}

/// The summary copy hides the most common plaintext credentials while not rewriting the actually
/// captured stdout field.
#[test]
fn summary_sample_masks_common_secret_assignments() {
    let (sample, redacted) = redact_summary_sample("user=kong token=abc123 done");
    assert!(redacted);
    assert!(sample.contains("token=[redacted]"));
    assert!(!sample.contains("abc123"));

    // An empty assignment followed by multi-byte UTF-8 text must not split characters out of
    // bounds and panic.
    let (empty_utf8, empty_redacted) = redact_summary_sample("password= a中中中");
    assert!(!empty_redacted);
    assert_eq!(empty_utf8, "password= a中中中");
}

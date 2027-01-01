//! Batch JSON contract regression for the `asset-url` subcommand, reusing the golden samples of
//! the protocol contract tests.
//!
//! The sample lists stay verbatim identical to `sdk/protocol/tests/asset_url_contract.rs`; when
//! adjusting them, update both sides in sync. This test verifies stdin/stdout behavior through the
//! real binary: no network, no credential reads, and a batch request containing rejected entries
//! fails with a non-zero status and distinguishable per-entry results.
//!
//! @author kongweiguang

use std::process::{Command, Stdio};

use serde_json::Value;

/// Inputs that must be accepted: verbatim identical to ACCEPTED in the protocol contract tests.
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

/// Inputs that must be rejected: verbatim identical to REJECTED in the protocol contract tests
/// (the expected reason is reflected in assertions).
const REJECTED: &[&str] = &[
    "ftp://example.com/asset",
    "data:text/plain,asset",
    "https://user:pass@example.com/asset",
    "https://user@example.com/asset",
    "http://@emptyuser.com/asset",
    "http://:@emptypass.com/asset",
    "http://user:@host.example/asset",
    "http://:pass@host.example/asset",
    "https://@/asset",
    "https://example.com/asset#fragment",
    "",
    "https:///missing",
    "https:////example.com/asset",
    "https:/example.com/asset",
    "http:example.com/asset",
    "http:",
    "https://example.com/a\tb",
    " https://example.com/asset",
    "https://example.com/asset ",
    "https://exa\u{7f}mple.com/asset",
    "https://example.com/a\\b",
    "https://example.com\\asset",
    "http://example.com:0/asset",
    "https://example.com:0/asset",
];

/// Run the CLI in a temp directory, inject stdin, and capture stdout/stderr.
fn run_cli(stdin: &str) -> (std::process::Output, String) {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_kerminal-plugin"))
        .arg("asset-url")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("CLI should start");
    child
        .stdin
        .as_mut()
        .expect("stdin pipe")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    let output = child.wait_with_output().expect("CLI should finish");
    // Take stdout before handing over output, avoiding borrowing the moved struct again when
    // returning the tuple.
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    (output, stdout)
}

#[test]
/// An all-accepted batch request returns a zero status and gives the normalized URL per entry.
fn accepted_batch_succeeds_with_normalized_urls() {
    let request = serde_json::json!({ "urls": ACCEPTED });
    let (output, stdout) = run_cli(&request.to_string());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: Value = serde_json::from_str(&stdout).expect("stdout JSON");
    assert_eq!(payload["allAccepted"], true);
    let results = payload["results"].as_array().expect("results array");
    assert_eq!(results.len(), ACCEPTED.len());
    for (index, (entry, raw)) in results.iter().zip(ACCEPTED).enumerate() {
        assert_eq!(entry["index"], index);
        assert_eq!(entry["ok"], true, "{raw}");
        assert!(entry["normalized"].is_string(), "{raw}");
        // Successful entries must carry parser fields, so the marketplace side can avoid a second
        // parse.
        assert!(entry["scheme"].is_string(), "{raw}");
        assert!(entry["host"].is_string(), "{raw}");
        assert!(entry["port"].is_u64(), "{raw}");
    }
    // IDN originals normalize to A-labels per the shared contract, and the registration side can
    // compare verified host labels such as xn--2ba directly.
    let normalized: Vec<&str> = results
        .iter()
        .filter_map(|entry| entry["normalized"].as_str())
        .collect();
    assert!(
        normalized.iter().any(|url| url.contains("xn--2ba.tv")),
        "{normalized:?}"
    );
}

#[test]
/// A successful entry's scheme/host/port come from the same parsed object: normal domains, IDN,
/// IPv6, explicit and default ports.
///
/// host is the parser's `host_str()` verbatim (IPv6 keeps brackets), port is the effective port
/// (explicit takes precedence, otherwise the protocol default), and scheme is always lowercase.
fn parsed_fields_cover_domains_idn_ipv6_and_ports() {
    let request = serde_json::json!({
        "urls": [
            "https://example.com/asset",
            "http://example.com:8443/asset",
            "https://例子.测试/asset",
            "https://[2001:db8::1]:8443/asset",
            "http://10.0.0.5/asset",
        ]
    });
    let (output, stdout) = run_cli(&request.to_string());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: Value = serde_json::from_str(&stdout).expect("stdout JSON");
    let results = payload["results"].as_array().expect("results array");

    // Normal domain + default port; scheme is lowercased by the parser.
    assert_eq!(results[0]["scheme"], "https");
    assert_eq!(results[0]["host"], "example.com");
    assert_eq!(results[0]["port"], 443);
    // An explicit port takes precedence over the protocol default.
    assert_eq!(results[1]["scheme"], "http");
    assert_eq!(results[1]["port"], 8443);
    // The host of a Unicode IDN is the parser-produced A-label text verbatim.
    assert_eq!(results[2]["host"], "xn--fsqu00a.xn--0zwm56d");
    assert_eq!(results[2]["port"], 443);
    // The IPv6 host keeps the bracket convention; port is the explicit value.
    assert_eq!(results[3]["host"], "[2001:db8::1]");
    assert_eq!(results[3]["port"], 8443);
    assert_eq!(results[4]["scheme"], "http");
    assert_eq!(results[4]["host"], "10.0.0.5");
    assert_eq!(results[4]["port"], 80);
}

#[test]
/// A batch request with rejected entries fails with a non-zero status, while stdout still gives a
/// distinguishable error classification per entry.
fn rejected_batch_fails_with_distinguishable_reasons() {
    let request = serde_json::json!({ "urls": REJECTED });
    let (output, stdout) = run_cli(&request.to_string());
    assert!(!output.status.success(), "batch with rejections must fail");
    let payload: Value = serde_json::from_str(&stdout).expect("stdout JSON still emitted");
    assert_eq!(payload["allAccepted"], false);
    let results = payload["results"].as_array().expect("results array");
    assert_eq!(results.len(), REJECTED.len());
    for (entry, raw) in results.iter().zip(REJECTED) {
        assert_eq!(entry["ok"], false, "{raw}");
        let reason = entry["error"].as_str().expect("error text");
        assert!(!reason.is_empty(), "{raw}");
        // The error text is a fixed rule name and must not contain the raw input (even a prefix
        // embedded in the error counts as a leak); an empty sample's contains("") is always true and
        // not discriminative, so only check non-empty inputs.
        if !raw.is_empty() {
            assert!(!reason.contains(*raw), "error must not contain the input");
        }
    }
    // Credential-like and fragment-like cases map to different fixed messages, so callers can
    // distinguish failure categories.
    let userinfo = results[2]["error"].as_str().unwrap();
    let fragment = results[9]["error"].as_str().unwrap();
    let zero_port = results[22]["error"].as_str().unwrap();
    assert_ne!(userinfo, fragment);
    assert_ne!(userinfo, zero_port);
    assert_ne!(fragment, zero_port);
}

#[test]
/// A rejected URL with a sensitive query must not carry the token into either stdout or stderr.
///
/// Assertion failure logs themselves output only booleans and do not print the output content,
/// avoiding the test leaking the marker secret.
fn rejected_url_with_secret_query_does_not_leak_marker() {
    let marker = "leaked-secret-marker-3f9d";
    let secret_url = format!("https://user:pass@example.com/asset?token={marker}");
    let request = serde_json::json!({ "urls": [secret_url] });
    let (output, stdout) = run_cli(&request.to_string());
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!stdout.contains(marker), "stdout leaked the marker");
    assert!(!stderr.contains(marker), "stderr leaked the marker");
}

#[test]
/// locations checks require a valid base and judge relative and absolute Locations under the same
/// contract.
///
/// Successful redirect-target entries output the same parser fields as the initial URL; a relative
/// Location inherits the base's scheme/host and takes the base's default port.
fn locations_checks_use_base_and_share_contract() {
    let request = serde_json::json!({
        "base": "https://public.example:8443/asset",
        "locations": ["/next", "//cdn.example/asset", "//@host/path", "#fragment"]
    });
    let (output, stdout) = run_cli(&request.to_string());
    assert!(!output.status.success(), "batch with rejections must fail");
    let payload: Value = serde_json::from_str(&stdout).expect("stdout JSON");
    let results = payload["results"].as_array().expect("results array");
    assert_eq!(results.len(), 4);
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[1]["ok"], true);
    assert_eq!(results[2]["ok"], false);
    assert_eq!(results[3]["ok"], false);
    // A relative Location inherits the base origin: scheme/host match the base, and port takes
    // the base's explicit value.
    assert_eq!(results[0]["scheme"], "https");
    assert_eq!(results[0]["host"], "public.example");
    assert_eq!(results[0]["port"], 8443);
    assert_eq!(results[0]["normalized"], "https://public.example:8443/next");
    // An absolute redirect target outputs fields by its own authority.
    assert_eq!(results[1]["host"], "cdn.example");
    assert_eq!(results[1]["port"], 443);
}

#[test]
/// Invalid base, invalid JSON, and missing fields all fail with explicit errors; no input must not
/// be treated as all-passed.
///
/// Explicit base validation precedes required-field checks: even with no urls/locations, a bad
/// base must yield an explicit failure per the shared contract, not be masked by an earlier
/// structural error.
fn invalid_requests_fail_explicitly() {
    for (request, marker) in [
        (
            r#"{"urls": [], "base": "http://@bad.example/"}"#,
            "base 不是合法",
        ),
        // A request with no entry fields also validates base first, then reports missing
        // urls/locations.
        (r#"{"base": "http://example.com:0/"}"#, "base 不是合法"),
        (r#"{"locations": ["/next"]}"#, "base"),
        (r#"{"unknown": 1}"#, "请求 JSON 无效"),
        (r#"not json"#, "请求 JSON 无效"),
    ] {
        let (output, _) = run_cli(request);
        assert!(!output.status.success(), "{request}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(marker), "{request}: {stderr}");
    }
}

#[test]
/// A request missing both urls and locations fails independently, distinguishable from a base error.
fn missing_entry_fields_fail_explicitly() {
    let (output, _) = run_cli(r#"{}"#);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("必须包含 urls 或 locations"), "{stderr}");
    assert!(!stderr.contains("base 不是合法"), "{stderr}");
}

#[test]
/// A valid base without locations produces no entries and does not fail; the request contract
/// allows checking only the base itself.
fn valid_base_without_locations_succeeds() {
    let (output, stdout) = run_cli(r#"{"urls": [], "base": "https://mirror.example:8443/a"}"#);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: Value = serde_json::from_str(&stdout).expect("stdout JSON");
    assert_eq!(payload["allAccepted"], true);
    assert_eq!(payload["results"].as_array().expect("results").len(), 0);
}

#[test]
/// JSON parse errors output only fixed messages: the raw unknown field name (possibly a
/// credential-bearing URL misspelled as a key) is never echoed.
fn parse_errors_do_not_echo_sensitive_keys() {
    // When a caller misspells a token-bearing URL as a JSON key, serde_json's unknown field error
    // would carry the raw key; here we assert neither stderr nor stdout contains it.
    let secret_key = r#"{"https://example.com/asset?token=topsecret": 1}"#;
    let (output, stdout) = run_cli(secret_key);
    assert!(!output.status.success());
    let rendered = format!("{} {}", String::from_utf8_lossy(&output.stderr), stdout);
    assert!(!rendered.contains("topsecret"), "{rendered}");
    assert!(!rendered.contains("token="), "{rendered}");
    assert!(rendered.contains("请求 JSON 无效"), "{rendered}");
}

#[test]
/// asset-url rejects any arguments, keeping the pure-computation entry free of paths,
/// credentials, or side effects.
fn asset_url_rejects_arguments() {
    let output = Command::new(env!("CARGO_BIN_EXE_kerminal-plugin"))
        .args(["asset-url", "--out", "x"])
        .output()
        .expect("CLI should start");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("不接受参数"), "{stderr}");
}

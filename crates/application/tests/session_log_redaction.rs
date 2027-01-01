//! Test the masking rules used for sharing terminal outputs at the application layer.
//!
//! @author kongweiguang

use kerminal_application::sessions::logging::redact_terminal_text;

/// Fix the rules for old version credentials, Bearer, and API keys to prevent conflicts between logs and MCP snapshots.
#[test]
fn redacts_legacy_terminal_secret_shapes() {
    let input = "password=fixture-secret bearer fixture-token-1234567890 sk-abcdefghij123456";

    let (redacted, changed) = redact_terminal_text(input);

    assert!(changed);
    assert!(!redacted.contains("fixture-secret"));
    assert!(!redacted.contains("fixture-token-1234567890"));
    assert!(!redacted.contains("sk-abcdefghij123456"));
    assert!(redacted.contains("password=[已脱敏]"));
    assert!(redacted.contains("bearer [已脱敏]"));
    assert!(redacted.contains("[已脱敏:api-key]"));
}

/// If there is no matching text, the entire content must be reported byte by byte, and it should be indicated that no changes have occurred. This facilitates the use of the “redacted” flag by MCP, allowing it to retain its semantic meaning.
#[test]
fn leaves_unmatched_terminal_text_unchanged() {
    let input = "ordinary terminal output and tokenized command";

    let (redacted, changed) = redact_terminal_text(input);

    assert!(!changed);
    assert_eq!(redacted.as_str(), input);
}

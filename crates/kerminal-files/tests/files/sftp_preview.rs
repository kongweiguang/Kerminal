//! UTF-8 truncation boundary regression tests for SFTP preview.
//!
//! @author kongweiguang

use super::is_binary_preview;

/// Multi-byte UTF-8 characters keep the readable prefix when they are incomplete only at the budget boundary.
#[test]
fn incomplete_truncated_utf8_tail_is_not_binary() {
    assert!(!is_binary_preview(&[0xe4, 0xb8], true));
}

/// Non-trailing bad bytes, non-truncated incomplete characters, and NUL bytes all keep the binary classification.
#[test]
fn invalid_utf8_or_nul_is_binary() {
    assert!(is_binary_preview(&[0xe4, 0xb8], false));
    assert!(is_binary_preview(&[b'a', 0xff], true));
    assert!(is_binary_preview(b"text\0tail", true));
}

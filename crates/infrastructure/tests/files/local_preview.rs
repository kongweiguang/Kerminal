//! UTF-8 truncation boundary regression tests for local file preview.
//!
//! @author kongweiguang

use super::is_binary_preview;

/// When a CJK character is truncated at the preview limit, the text prefix must still be displayed instead of being sent to the editor.
#[test]
fn incomplete_truncated_utf8_tail_is_not_binary() {
    assert!(!is_binary_preview(&[0xe4, 0xb8], true));
}

/// Non-truncated invalid sequences and NUL bytes inside the file both indicate binary content, avoiding a wrongly offered text preview.
#[test]
fn invalid_utf8_or_nul_is_binary() {
    assert!(is_binary_preview(&[0xe4, 0xb8], false));
    assert!(is_binary_preview(&[b'a', 0xff], true));
    assert!(is_binary_preview(b"text\0tail", true));
}

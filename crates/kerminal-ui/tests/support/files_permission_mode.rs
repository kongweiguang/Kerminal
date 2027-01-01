//! Boundary tests for file permission input; no window is created and no local files are accessed.
//!
//! @author kongweiguang

use super::{format_octal_mode, format_symbolic_mode, parse_octal_mode};

/// Explicit input preserves special bits and rejects illegal digits and incomplete modes.
#[test]
fn parses_complete_octal_modes_without_guessing() {
    assert_eq!(parse_octal_mode("755"), Some(0o755));
    assert_eq!(parse_octal_mode("0755"), Some(0o755));
    assert_eq!(parse_octal_mode("0o4755"), Some(0o4755));
    assert_eq!(parse_octal_mode("07777"), Some(0o7777));
    assert_eq!(parse_octal_mode("0648"), None);
    assert_eq!(parse_octal_mode("75"), None);
    assert_eq!(parse_octal_mode("17777"), None);
    assert_eq!(parse_octal_mode(""), None);
}

/// POSIX symbolic format explicitly renders setuid, setgid and sticky execution-bit combinations.
#[test]
fn formats_special_bits_and_full_octal_value() {
    assert_eq!(format_octal_mode(0o4755), "4755");
    assert_eq!(format_symbolic_mode(0o4755), "rwsr-xr-x");
    assert_eq!(format_symbolic_mode(0o2750), "rwxr-s---");
    assert_eq!(format_symbolic_mode(0o1640), "rw-r----T");
}

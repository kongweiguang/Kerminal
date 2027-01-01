//! Lossless encoding of form separators, empty items, and Windows literal paths.
//!
//! @author kongweiguang

use super::{ListSeparator, format_list, parse_list};

/// The combination of boundary values is verified using a two-way, lossless encoding method. In particular, zero items, single empty items, and empty items at the end of the list cannot be combined together.
#[test]
fn list_text_roundtrips_special_values_without_shell_or_json_escaping() {
    let cases = [
        "",
        "plain",
        "中文",
        "ops,prod",
        "a\nb",
        "\r\n",
        "\r",
        "\"quoted\"",
        " leading ",
        r"C:\temp\new",
        r#""C:\Program Files\shell""#,
        "a=first\nNEXT=second",
    ];
    for separator in [ListSeparator::Lines, ListSeparator::Commas] {
        assert_eq!(parse_list("", separator).unwrap(), Vec::<String>::new());
        for first in cases {
            for second in cases {
                for values in [
                    vec![first.to_owned()],
                    vec![first.to_owned(), second.to_owned()],
                ] {
                    let encoded = format_list(&values, separator);
                    assert_eq!(
                        parse_list(&encoded, separator).unwrap(),
                        values,
                        "{encoded:?}"
                    );
                }
            }
        }
    }
}

/// The commonly used CRLF format is only standardized at the separation points between lines. Lines within quotes, backslashes, and double quotes are considered part of the value itself.
#[test]
fn line_input_keeps_legacy_blank_arguments_and_accepts_quoted_multiline_items() {
    assert_eq!(
        parse_list("--flag\r\n\r\nvalue\r\n", ListSeparator::Lines).unwrap(),
        ["--flag", "", "value", ""]
    );
    assert_eq!(
        parse_list("\"\"\n\"first\nsecond\"\nC:\\temp", ListSeparator::Lines).unwrap(),
        ["", "first\nsecond", "C:\\temp"]
    );
}

/// Tags ignore any spaces or empty sections between tags. However, explicitly referenced empty tags and boundaries still can be filled with valid values.
#[test]
fn comma_input_distinguishes_syntax_whitespace_from_quoted_content() {
    assert_eq!(
        parse_list(
            " ops, , \"prod,cn\", \"\"\"quoted\"\"\", \"\", \" space \"",
            ListSeparator::Commas
        )
        .unwrap(),
        ["ops", "prod,cn", "\"quoted\"", "", " space "]
    );
}

/// Invalid references must be prevented from being submitted. It’s not allowed to split a single reference into multiple parameters or tags without any restrictions.
#[test]
fn incomplete_quotes_and_text_after_closing_quote_are_rejected() {
    for separator in [ListSeparator::Lines, ListSeparator::Commas] {
        for invalid in ["\"unclosed", "\"closed\"garbage", "\"one\" \"two\""] {
            assert!(parse_list(invalid, separator).is_err(), "{invalid:?}");
        }
    }
}

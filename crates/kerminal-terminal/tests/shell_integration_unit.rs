//! OSC 133/7 chunked parsing, directory validation, and capacity boundary regression.
//!
//! @author kongweiguang

#[path = "../src/shell_integration.rs"]
mod shell_integration;

use shell_integration::{Osc133Scanner, ShellIntegrationMarker};

/// Projects the scanner's real ordered offset results into the marker sequence used by assertions.
///
/// @author kongweiguang
fn markers(scanner: &mut Osc133Scanner, bytes: &[u8]) -> Vec<ShellIntegrationMarker> {
    scanner
        .advance_with_offsets(bytes)
        .into_iter()
        .map(|event| event.marker)
        .collect()
}

#[test]
/// Verifies ESC/OSC/ST and BEL split across multiple PTY chunks still produce real markers in wire order.
///
/// @author kongweiguang
fn parses_fragmented_osc133_markers() {
    let mut scanner = Osc133Scanner::default();
    assert!(markers(&mut scanner, b"prompt\x1b").is_empty());
    assert!(markers(&mut scanner, b"]133;A\x1b").is_empty());
    assert_eq!(
        markers(&mut scanner, b"\\\x1b]133;B\x07"),
        vec![
            ShellIntegrationMarker::PromptStart,
            ShellIntegrationMarker::PromptEnd
        ],
    );
    assert_eq!(
        markers(&mut scanner, b"\x1b]133;C\x07\x1b]133;D;23;more\x1b\\"),
        vec![
            ShellIntegrationMarker::CommandStart,
            ShellIntegrationMarker::CommandFinished {
                exit_code: Some(23)
            },
        ],
    );
}

#[test]
/// Rejects similar OSC numbers; an invalid exit code still keeps the D boundary but projects to unknown state.
///
/// @author kongweiguang
fn ignores_non_133_and_invalid_exit_status() {
    let mut scanner = Osc133Scanner::default();
    assert_eq!(
        markers(
            &mut scanner,
            b"\x1b]1334;A\x07\x1b]0;133;A\x07\x1b]133;D;x\x07"
        ),
        vec![ShellIntegrationMarker::CommandFinished { exit_code: None }],
    );
    assert_eq!(
        markers(&mut scanner, b"\x1b]133;D\x07"),
        vec![ShellIntegrationMarker::CommandFinished { exit_code: None }],
    );
}

#[test]
/// An overlong OSC does not accumulate extra memory; after the terminator the parser can still recognize subsequent valid events.
///
/// @author kongweiguang
fn discards_oversized_osc_and_recovers() {
    let mut scanner = Osc133Scanner::default();
    let mut bytes = b"\x1b]133;".to_vec();
    bytes.extend(std::iter::repeat_n(b'x', 4096));
    bytes.extend_from_slice(b"\x07\x1b]133;A\x07");
    assert_eq!(
        markers(&mut scanner, &bytes),
        vec![ShellIntegrationMarker::PromptStart]
    );
}

/// Verifies the exclusive end offset of a complete OSC points to the real chunk position, including a fragmented sequence starting in the previous chunk.
///
/// @author kongweiguang
#[test]
fn reports_marker_completion_offsets_across_chunks() {
    use shell_integration::ShellIntegrationMarker;

    let mut scanner = Osc133Scanner::default();
    assert!(scanner.advance_with_offsets(b"prefix\x1b]133;C").is_empty());
    let events = scanner.advance_with_offsets(b"\x07output\x1b]133;D;4\x1b\\tail");

    assert_eq!(events.len(), 2);
    assert_eq!(events[0].marker, ShellIntegrationMarker::CommandStart);
    assert_eq!(events[0].end_offset, 1);
    assert_eq!(
        events[1].marker,
        ShellIntegrationMarker::CommandFinished { exit_code: Some(4) }
    );
    assert_eq!(events[1].end_offset, b"\x07output\x1b]133;D;4\x1b\\".len());
}

/// URI UTF8 and terminator can both span PTY chunks; directory events must not mix into OSC133 command boundaries.
///
/// @author kongweiguang
#[test]
fn parses_fragmented_osc7_without_changing_shell_markers() {
    let mut scanner = Osc133Scanner::default();
    assert!(markers(&mut scanner, b"\x1b]7;file://server/srv/%E4%B8").is_empty());
    assert_eq!(scanner.take_current_working_directory(), None);
    assert!(markers(&mut scanner, b"%AD%E6%96%87%20%23%25\x1b").is_empty());
    assert_eq!(scanner.take_current_working_directory(), None);
    assert_eq!(
        markers(&mut scanner, b"\\\x1b]133;A\x07"),
        vec![ShellIntegrationMarker::PromptStart],
    );
    assert_eq!(
        scanner.take_current_working_directory().as_deref(),
        Some("/srv/中文 #%"),
    );
    assert_eq!(scanner.take_current_working_directory(), None);
}

/// Decodes only the path, not treating the URI host as routing info; a Windows drive URI projects to a native absolute path.
///
/// @author kongweiguang
#[test]
fn accepts_absolute_file_uris_and_normalizes_drive_paths() {
    let mut scanner = Osc133Scanner::default();
    for (uri, expected) in [
        ("file:///", "/"),
        ("file://localhost/srv/a%2fb", "/srv/a/b"),
        ("file://[::1]/srv/work", "/srv/work"),
        ("file:///C%3A/Users/a%20b", "C:/Users/a b"),
        ("file:////server/share", "//server/share"),
    ] {
        assert!(markers(&mut scanner, format!("\x1b]7;{uri}\x07").as_bytes()).is_empty());
        assert_eq!(
            scanner.take_current_working_directory().as_deref(),
            Some(expected)
        );
    }
}

/// Invalid protocol, relative path, bad UTF8, and control bytes all fail closed, not overriding the previously valid pending notification.
///
/// @author kongweiguang
#[test]
fn invalid_directory_notifications_do_not_replace_the_last_valid_path() {
    let mut scanner = Osc133Scanner::default();
    for uri in [
        "http:///srv/work",
        "file:/srv/work",
        "file://server",
        "file://user@server/srv/work",
        "file://server:22/srv/work",
        "file:///srv/raw space",
        "file:///srv/raw#fragment",
        "file:///srv/raw?query",
        "file:///srv/raw\\path",
        "file:///srv/%",
        "file:///srv/%0",
        "file:///srv/%GG",
        "file:///srv/%FF",
        "file:///srv/%C0%AF",
        "file:///srv/%00",
        "file:///srv/%0A",
        "file:///srv/%1B",
        "file:///srv/%7F",
        "file:///srv/%C2%85",
    ] {
        markers(&mut scanner, b"\x1b]7;file:///valid\x07");
        markers(&mut scanner, format!("\x1b]7;{uri}\x07").as_bytes());
        assert_eq!(
            scanner.take_current_working_directory().as_deref(),
            Some("/valid"),
            "invalid URI changed the pending directory: {uri}",
        );
    }
}

/// A single malicious OSC7 cannot expand scanner memory or swallow subsequent directory/command events; cross-chunk uses the same budget.
///
/// @author kongweiguang
#[test]
fn oversized_directory_is_discarded_and_following_events_recover() {
    let mut scanner = Osc133Scanner::default();
    markers(&mut scanner, b"\x1b]7;file:///old\x07\x1b]7;file:///");
    for _ in 0..32 {
        markers(&mut scanner, &[b'x'; 1024]);
    }
    assert_eq!(
        markers(&mut scanner, b"\x1b\\\x1b]7;file:///next\x07\x1b]133;B\x07"),
        vec![ShellIntegrationMarker::PromptEnd],
    );
    assert_eq!(
        scanner.take_current_working_directory().as_deref(),
        Some("/next")
    );
}

/// A cancel control character terminates an unfinished directory notification; subsequent new OSC must still be parsed separately per original chunk boundaries.
///
/// @author kongweiguang
#[test]
fn cancelled_directory_notification_does_not_consume_the_next_osc() {
    for cancel in [0x18, 0x1a] {
        let mut scanner = Osc133Scanner::default();
        markers(
            &mut scanner,
            b"\x1b]7;file:///valid\x07\x1b]7;file:///unfinished",
        );
        assert!(markers(&mut scanner, &[cancel]).is_empty());
        assert_eq!(
            scanner.take_current_working_directory().as_deref(),
            Some("/valid"),
        );
        assert_eq!(
            markers(&mut scanner, b"\x1b]7;file:///next\x07\x1b]133;A\x07"),
            vec![ShellIntegrationMarker::PromptStart],
        );
        assert_eq!(
            scanner.take_current_working_directory().as_deref(),
            Some("/next"),
        );
    }
}

/// Verifies the notification still uses the same cross-chunk scanner and can clear staged events after consumption.
///
/// @author kongweiguang
#[test]
fn notifications_share_scanner_and_report_offsets() {
    let mut scanner = Osc133Scanner::default();
    assert!(scanner.advance_with_offsets(b"\x1b]9;hello").is_empty());
    assert!(scanner.take_notifications().is_empty());
    let events =
        scanner.advance_with_offsets(b"\x07\x1b]777;notify;title;body\x1b\\\x1b]133;A\x07");
    let notifications = scanner.take_notifications();
    assert_eq!(notifications.len(), 2);
    assert_eq!(notifications[0].end_offset, 1);
    assert_eq!(notifications[0].title, None);
    assert_eq!(notifications[0].body, "hello");
    assert_eq!(notifications[1].title.as_deref(), Some("title"));
    assert_eq!(notifications[1].body, "body");
    assert_eq!(events[0].marker, ShellIntegrationMarker::PromptStart);
    assert!(scanner.take_notifications().is_empty());
}

/// An OSC not terminated by ST and interrupted by a new ESC must not swallow the immediately following valid directory and command markers.
///
/// @author kongweiguang
#[test]
fn interrupted_osc_recovers_when_the_next_start_crosses_chunks() {
    let mut scanner = Osc133Scanner::default();
    assert!(markers(&mut scanner, b"\x1b]7;file:///unfinished\x1b").is_empty());
    assert_eq!(
        markers(
            &mut scanner,
            b"]7;file:///%E4%B8%AD%20%25\x07\x1b]133;B\x07"
        ),
        vec![ShellIntegrationMarker::PromptEnd],
    );
    assert_eq!(
        scanner.take_current_working_directory().as_deref(),
        Some("/中 %"),
    );
}

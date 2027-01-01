//! Regression for overlong OSC isolation, recovery, and host event order at the terminal entry.
//!
//! @author kongweiguang

use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
use kerminal_terminal::{
    TerminalEngine, TerminalHostEvent, TerminalLimits, snapshot::PlainTextSnapshotRequest,
};

/// Uses a real Alacritty Processor, covering the integration layer and not just the filter itself.
///
/// @author kongweiguang
fn engine() -> TerminalEngine {
    TerminalEngine::new(
        SessionId::new(),
        TerminalSize::new(80, 3, 0, 0).expect("valid dimensions"),
        TerminalLimits::default(),
    )
    .expect("bounded engine")
}

/// Overlong notifications, clipboard, and unknown OSC must not trigger host actions or leak their body before BEL/ST.
///
/// @author kongweiguang
#[test]
fn oversized_osc_is_discarded_and_next_events_are_preserved() {
    for prefix in [
        b"9;".as_slice(),
        b"777;notify;title;",
        b"52;c;",
        b"0;",
        b"999;",
    ] {
        for terminator in [b"\x07".as_slice(), b"\x1b\\"] {
            let mut terminal = engine();
            let initial = terminal.process_output(&[b"before\x1b]".as_slice(), prefix].concat());
            assert!(initial.host_events.is_empty());
            for _ in 0..64 {
                let output = terminal.process_output(&[b'A'; 4096]);
                assert!(output.host_events.is_empty());
                assert!(output.title_changed.is_none());
                assert_eq!(output.bell_count, 0);
            }
            for byte in terminator {
                let output = terminal.process_output(&[*byte]);
                assert!(output.host_events.is_empty());
                assert_eq!(output.bell_count, 0);
            }
            let output = terminal.process_output(b"after\x1b]52;c;aGk=\x07\x1b]9;ok\x07");
            assert!(matches!(&output.host_events[..], [
                TerminalHostEvent::ClipboardStore { text, .. },
                TerminalHostEvent::DesktopNotification { title: None, body }
            ] if text == "hi" && body == "ok"));
            let plain = terminal.plaintext_snapshot(PlainTextSnapshotRequest {
                include_scrollback: true,
                max_lines: 3,
                max_bytes: Some(256),
            });
            assert!(plain.text.contains("beforeafter"), "{}", plain.text);
        }
    }
}

/// Reconnect must discard an overlong OSC not yet finished in the previous epoch, avoiding masking ordinary output of the new session.
///
/// @author kongweiguang
#[test]
fn reconnect_clears_osc_filter_state() {
    let mut terminal = engine();
    terminal.process_output(b"\x1b]52;c;");
    terminal.process_output(&vec![b'A'; 20_000]);
    terminal.reset_for_reconnect().expect("same-size reconnect");
    let output = terminal.process_output(b"new\x1b]9;ready\x07");
    assert!(
        matches!(&output.host_events[..], [TerminalHostEvent::DesktopNotification { body, .. }] if body == "ready")
    );
    let plain = terminal.plaintext_snapshot(PlainTextSnapshotRequest {
        include_scrollback: false,
        max_lines: 3,
        max_bytes: Some(64),
    });
    assert!(plain.text.contains("new"));
}

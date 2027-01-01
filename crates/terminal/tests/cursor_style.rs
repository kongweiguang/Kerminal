//! Verifies terminal cursor shape source bits stay accurate across PTY chunks and reset sequences.
//!
//! @author kongweiguang

use kerminal_domain::identity::SessionId;
use kerminal_domain::sessions::TerminalSize;
use kerminal_terminal::engine::{TerminalEngine, TerminalLimits};
use kerminal_terminal::snapshot::RenderSnapshotRequest;

/// Creates a bounded grid, so the test directly checks real parser output without exposing the private scanner.
///
/// @author kongweiguang
fn engine() -> TerminalEngine {
    let size = TerminalSize::new(80, 24, 0, 0).expect("positive terminal size");
    TerminalEngine::new(SessionId::new(), size, TerminalLimits::default())
        .expect("bounded terminal engine")
}

/// Only a complete, valid DECSCUSR can set the source, and both RIS/DECSTR restore user default priority.
///
/// @author kongweiguang
#[test]
fn cursor_style_source_tracks_fragmented_decscusr_and_resets() {
    let mut engine = engine();
    assert!(
        !engine
            .render_snapshot(RenderSnapshotRequest::default())
            .cursor
            .style_from_terminal
    );

    engine.process_output(b"\x1b[");
    engine.process_output(b"5 ");
    assert!(
        !engine
            .render_snapshot(RenderSnapshotRequest::default())
            .cursor
            .style_from_terminal
    );
    engine.process_output(b"q");
    assert!(
        engine
            .render_snapshot(RenderSnapshotRequest::default())
            .cursor
            .style_from_terminal
    );

    engine.process_output(b"\x1b[!");
    assert!(
        engine
            .render_snapshot(RenderSnapshotRequest::default())
            .cursor
            .style_from_terminal
    );
    engine.process_output(b"p");
    assert!(
        !engine
            .render_snapshot(RenderSnapshotRequest::default())
            .cursor
            .style_from_terminal
    );

    engine.process_output(b"\x1b[3 q");
    assert!(
        engine
            .render_snapshot(RenderSnapshotRequest::default())
            .cursor
            .style_from_terminal
    );
    engine.process_output(b"\x1b");
    engine.process_output(b"c");
    assert!(
        !engine
            .render_snapshot(RenderSnapshotRequest::default())
            .cursor
            .style_from_terminal
    );
}

/// Ignores forged CSI bytes in OSC and cursor parameters beyond the DEC standard range.
///
/// @author kongweiguang
#[test]
fn cursor_style_source_ignores_osc_payload_and_invalid_parameters() {
    let mut engine = engine();
    engine.process_output(b"\x1b]0;\x1b[5 q\x07");
    engine.process_output(b"\x1b[7 q");
    engine.process_output(b"\x1b[1;2 q");

    assert!(
        !engine
            .render_snapshot(RenderSnapshotRequest::default())
            .cursor
            .style_from_terminal
    );
}

/// Chunked DEC mode 12 and DECSCUSR should both update the blink source, returning to user default behavior after reset.
///
/// @author kongweiguang
#[test]
fn cursor_blink_source_tracks_protocol_overrides_and_reset() {
    let mut engine = engine();
    let snapshot = |engine: &mut TerminalEngine| {
        engine
            .render_snapshot(RenderSnapshotRequest::default())
            .cursor
    };
    assert!(!snapshot(&mut engine).blink_from_terminal);

    engine.process_output(b"\x1b[?1;1");
    assert!(!snapshot(&mut engine).blink_from_terminal);
    engine.process_output(b"2h");
    let cursor = snapshot(&mut engine);
    assert!(cursor.blink_from_terminal);
    assert!(cursor.blinking);
    assert!(!cursor.style_from_terminal);

    engine.process_output(b"\x1b[?12l");
    let cursor = snapshot(&mut engine);
    assert!(cursor.blink_from_terminal);
    assert!(!cursor.blinking);

    engine.process_output(b"\x1b[5 q");
    let cursor = snapshot(&mut engine);
    assert!(cursor.style_from_terminal);
    assert!(cursor.blink_from_terminal);
    assert!(cursor.blinking);

    engine.process_output(b"\x1b[0 q");
    let cursor = snapshot(&mut engine);
    assert!(!cursor.style_from_terminal);
    assert!(!cursor.blink_from_terminal);

    engine.process_output(b"\x1b]0;\x1b[?12h\x07");
    assert!(!snapshot(&mut engine).blink_from_terminal);
    engine.process_output(b"\x1b[?12h\x1b[!p");
    assert!(!snapshot(&mut engine).blink_from_terminal);
    engine.process_output(b"\x1b[?12h\x1bc");
    assert!(!snapshot(&mut engine).blink_from_terminal);
}

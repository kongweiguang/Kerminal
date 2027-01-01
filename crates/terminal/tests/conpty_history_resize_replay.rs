//! Pins the real ConPTY redraw sequence, preventing pure grid row-expansion tests from missing the subsequent history overwrite.
//!
//! @author kongweiguang

use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
use kerminal_terminal::{
    engine::{TerminalEngine, TerminalLimits, TerminalResizePolicy},
    snapshot::PlainTextSnapshotRequest,
};

const INITIAL: &[u8] = include_bytes!("fixtures/conpty-history-initial.vt");
const EXPANDED: &[u8] = include_bytes!("fixtures/conpty-history-expanded.vt");
const RETURNED: &[u8] = include_bytes!("fixtures/conpty-history-returned.vt");

/// Constructs the engine at the initial size captured at capture time; the explicit policy makes the failure control and the actual fix consume the same bytes.
///
/// @author kongweiguang
fn engine(policy: TerminalResizePolicy) -> TerminalEngine {
    TerminalEngine::new_with_resize_policy(
        SessionId::new(),
        TerminalSize::new(52, 15, 0, 0).expect("captured initial dimensions"),
        TerminalLimits::default(),
        policy,
    )
    .expect("bounded captured terminal")
}

/// Extracts numbers from complete, untruncated history; comparing order checks loss, duplication, and out-of-range at once.
///
/// @author kongweiguang
fn history_ids(terminal: &TerminalEngine) -> Vec<u16> {
    let snapshot = terminal.plaintext_snapshot(PlainTextSnapshotRequest {
        include_scrollback: true,
        max_lines: 2000,
        max_bytes: Some(64 * 1024),
    });
    assert!(!snapshot.truncated);
    snapshot
        .text
        .lines()
        .filter_map(|line| line.strip_prefix("R40-IDLE-"))
        .filter_map(|tail| tail.get(..3)?.parse().ok())
        .collect()
}

/// resize must precede the PTY redraw triggered by that size, avoiding tests covering only the static grid and missing the real overwrite order.
///
/// @author kongweiguang
fn resize_and_repaint(terminal: &mut TerminalEngine, columns: u16, rows: u16, bytes: &[u8]) {
    terminal
        .resize(TerminalSize::new(columns, rows, 0, 0).expect("captured resize dimensions"))
        .expect("captured resize");
    terminal.process_output(bytes);
}

/// Windows 11 ConPTY redraw does not resend 145/146; the dedicated policy must keep all Unicode-numbered lines after row expansion and shrinking back.
///
/// @author kongweiguang
#[test]
fn captured_conpty_repaint_preserves_all_history_ids() {
    let mut terminal = engine(TerminalResizePolicy::ConPty);
    terminal.process_output(INITIAL);
    let expected = (1..=160).collect::<Vec<_>>();
    assert_eq!(history_ids(&terminal), expected);

    resize_and_repaint(&mut terminal, 64, 17, EXPANDED);
    assert_eq!(history_ids(&terminal), expected);
    resize_and_repaint(&mut terminal, 52, 15, RETURNED);
    assert_eq!(history_ids(&terminal), expected);
}

/// The same-byte failure control pins the cause of the problem; the generic policy still applies to SSH/Unix but not to this ConPTY redraw contract.
///
/// @author kongweiguang
#[test]
fn captured_conpty_repaint_exposes_generic_history_overwrite() {
    let mut terminal = engine(TerminalResizePolicy::Generic);
    terminal.process_output(INITIAL);
    assert_eq!(history_ids(&terminal), (1..=160).collect::<Vec<_>>());

    resize_and_repaint(&mut terminal, 64, 17, EXPANDED);
    let expected = (1..=160)
        .filter(|id| !matches!(id, 145 | 146))
        .collect::<Vec<_>>();
    assert_eq!(history_ids(&terminal), expected);
    resize_and_repaint(&mut terminal, 52, 15, RETURNED);
    assert_eq!(history_ids(&terminal), expected);
}

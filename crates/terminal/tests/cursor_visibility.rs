//! Verifies ConPTY cursor visibility tracking across split packets, idempotency, and reset semantics, avoiding batching swallowing ordinary output.
//!
//! @author kongweiguang

use kerminal_terminal::cursor_visibility::CursorVisibilityTracker;

/// When hide and show are read in two parts, the segment boundary must report a new hidden cycle and a return to visible respectively.
///
/// @author kongweiguang
#[test]
fn hide_and_show_across_reads_report_both_boundaries() {
    let mut tracker = CursorVisibilityTracker::default();
    let hide = tracker.advance(b"\x1b[m\x1b[?25l");
    assert!(hide.newly_hidden);
    assert!(!hide.after_visible);
    let show = tracker.advance(b"\x1b[93m\x1b[1;20Hab \x08\x1b[?25h");
    assert!(!show.newly_hidden);
    assert!(show.after_visible);
}

/// Every split position can be parsed continuously, the final state is consistent, and an unclosed sequence does not change visibility early.
///
/// @author kongweiguang
#[test]
fn transitions_survive_every_split() {
    let wire = b"\x1b[m\x1b[?25lredraw\x1b[?25h";
    for split in 0..=wire.len() {
        let mut tracker = CursorVisibilityTracker::default();
        tracker.advance(&wire[..split]);
        let second = tracker.advance(&wire[split..]);
        assert!(second.after_visible, "split {split}");
        assert!(!second.newly_hidden, "split {split}");
    }
}

/// Ordinary output has no visibility switch, ending visible with no hidden cycle produced.
///
/// @author kongweiguang
#[test]
fn ordinary_output_keeps_cursor_visible() {
    let mut tracker = CursorVisibilityTracker::default();
    let change = tracker.advance(b"hello \x1b[31mworld\x1b[m");
    assert!(change.after_visible);
    assert!(!change.newly_hidden);
}

/// Repeated hide or repeated show stays idempotent, not letting the upper layer think a new wait cycle appeared.
///
/// @author kongweiguang
#[test]
fn repeated_visibility_requests_are_idempotent() {
    let mut tracker = CursorVisibilityTracker::default();
    let hidden = tracker.advance(b"\x1b[?25l\x1b[?25l\x1b[?25l");
    assert!(hidden.newly_hidden);
    assert!(!hidden.after_visible);
    let still_hidden = tracker.advance(b"\x1b[?25l");
    assert!(!still_hidden.newly_hidden);
    assert!(!still_hidden.after_visible);
    let shown = tracker.advance(b"\x1b[?25h\x1b[?25h");
    assert!(!shown.newly_hidden);
    assert!(shown.after_visible);
}

/// After a timeout release the cursor is still hidden; show->hide within the same segment must re-report a new hidden cycle.
///
/// @author kongweiguang
#[test]
fn show_then_hide_after_hidden_starts_new_cycle() {
    let mut tracker = CursorVisibilityTracker::default();
    assert!(tracker.advance(b"\x1b[?25l").newly_hidden);
    let change = tracker.advance(b"\x1b[?25h\x1b[?25l");
    assert!(change.newly_hidden);
    assert!(!change.after_visible);
    // Re-hiding within a new cycle is still a repeat and must not refresh the wait limit.
    let repeated = tracker.advance(b"\x1b[?25l");
    assert!(!repeated.newly_hidden);
    assert!(!repeated.after_visible);
}

/// A hide->show->hide starting from visible must likewise report a new cycle when hiding ends.
///
/// @author kongweiguang
#[test]
fn hide_show_hide_reports_unclosed_final_hide() {
    let mut tracker = CursorVisibilityTracker::default();
    let change = tracker.advance(b"\x1b[?25l\x1b[?25h\x1b[?25l");
    assert!(change.newly_hidden);
    assert!(!change.after_visible);
}

/// The same text in OSC/DCS is string body and must not be treated as CSI private mode.
///
/// @author kongweiguang
#[test]
fn string_control_payloads_do_not_change_visibility() {
    let mut tracker = CursorVisibilityTracker::default();
    let change = tracker.advance(b"\x1b]0;?25l\x07\x1bP?25l\x1b\\");
    assert!(!change.newly_hidden);
    assert!(change.after_visible);
}

/// A fake CSI inside an overlong OSC must not change batching visibility; after termination the real hide sequence must still take effect.
///
/// @author kongweiguang
#[test]
fn oversized_osc_does_not_escape_into_visibility_tracker() {
    let mut tracker = CursorVisibilityTracker::default();
    tracker.advance(b"\x1b]52;c;");
    for _ in 0..64 {
        let change = tracker.advance(&[b'A'; 4096]);
        assert!(change.after_visible);
        assert!(!change.newly_hidden);
    }
    let fake = tracker.advance(b"\x1b[?25l");
    assert!(fake.after_visible);
    assert!(!fake.newly_hidden);
    let real = tracker.advance(b"\x07\x1b[?25l");
    assert!(real.newly_hidden);
    assert!(!real.after_visible);
}

/// RIS restores the default visible cursor; RIS during hiding ends the wait.
///
/// @author kongweiguang
#[test]
fn reset_escape_restores_visibility() {
    let mut tracker = CursorVisibilityTracker::default();
    assert!(!tracker.advance(b"\x1b[?25l").after_visible);
    let change = tracker.advance(b"\x1bc");
    assert!(!change.newly_hidden);
    assert!(change.after_visible);
}

/// Consistent with vte ansi, private mode 25 can share a CSI with other parameters; must not match only single-parameter sequences.
///
/// @author kongweiguang
#[test]
fn multi_parameter_private_modes_include_cursor_visibility() {
    let mut tracker = CursorVisibilityTracker::default();
    let unrelated = tracker.advance(b"\x1b[?1049h");
    assert!(unrelated.after_visible);
    let hidden = tracker.advance(b"\x1b[?25;1l");
    assert!(hidden.newly_hidden);
    let shown = tracker.advance(b"\x1b[?25;1049h");
    assert!(shown.after_visible);
}

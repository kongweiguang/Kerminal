//! Verifies unified epoch behavior for alternate-screen protocol semantics, DECRQM reports, repeated/mixed switches, and screen resets.
//!
//! @author kongweiguang

use kerminal_domain::identity::SessionId;
use kerminal_domain::sessions::TerminalSize;
use kerminal_terminal::engine::{TerminalEngine, TerminalLimits, TerminalResizePolicy};
use kerminal_terminal::snapshot::{RenderSnapshotRequest, TerminalRow};

/// Creates a minimal terminal with observable grid and screen epoch.
fn engine() -> TerminalEngine {
    TerminalEngine::new(
        SessionId::new(),
        TerminalSize::new(24, 5, 0, 0).expect("positive terminal size"),
        TerminalLimits::default(),
    )
    .expect("bounded terminal engine")
}

/// Reads ASCII test cells, verifying the real column positions of primary screen, alternate screen, and saved-cursor write-back.
fn ascii_cell(row: &TerminalRow, column: u16) -> Option<char> {
    row.runs.iter().find_map(|run| {
        if column < run.start_column || column >= run.end_column {
            return None;
        }
        run.text.chars().nth(usize::from(column - run.start_column))
    })
}

/// Triggers one DECRQM private mode query and returns the raw report the parser writes to the PTY.
fn decrqm(terminal: &mut TerminalEngine, mode: u16) -> String {
    let query = format!("\x1b[?{mode}$p");
    let output = terminal.process_output(query.as_bytes());
    String::from_utf8(output.pty_writes.concat()).expect("DECRQM reply is ASCII")
}

/// 47/1047 stay consistent with the engine's native capability: ignore the mode, do not switch screens, do not move the saved cursor, and DECRQM reports unsupported.
///
/// @author kongweiguang
#[test]
fn unsupported_47_and_1047_do_not_fake_switch_or_corrupt_saved_cursor() {
    for mode in [47u16, 1047] {
        let mut terminal = engine();
        terminal.process_output(b"main-line");
        terminal.process_output(b"\x1b[2;6H\x1b7");
        let before = terminal.render_snapshot(RenderSnapshotRequest::default());
        assert!(
            !before.modes.alternate_screen,
            "mode {mode} starts on primary"
        );
        let initial_epoch = before.modes.screen_epoch;
        let initial_grid_epoch = before.grid_epoch;
        assert_eq!(decrqm(&mut terminal, mode), format!("\x1b[?{mode};0$y"));

        terminal.process_output(format!("\x1b[?{mode}h").as_bytes());
        let entered = terminal.render_snapshot(RenderSnapshotRequest::default());
        assert!(
            !entered.modes.alternate_screen,
            "mode {mode} is not a supported alternate-screen switch"
        );
        assert_eq!(entered.modes.screen_epoch, initial_epoch);
        assert_eq!(entered.grid_epoch, initial_grid_epoch);
        assert_eq!(ascii_cell(&entered.rows[0], 0), Some('m'));
        assert_eq!(ascii_cell(&entered.rows[0], 8), Some('e'));

        // Repeated enter and exit must be idempotent; DECRQM always reports NotSupported(0).
        terminal.process_output(format!("\x1b[?{mode}h\x1b[?{mode}l").as_bytes());
        assert_eq!(decrqm(&mut terminal, mode), format!("\x1b[?{mode};0$y"));
        let repeated = terminal.render_snapshot(RenderSnapshotRequest::default());
        assert!(!repeated.modes.alternate_screen);
        assert_eq!(repeated.modes.screen_epoch, initial_epoch);
        assert_eq!(repeated.grid_epoch, initial_grid_epoch);

        // The ignored 47/1047 must not overwrite the DECSC saved position: after restoring, writes should land at the original saved (row1, col5).
        terminal.process_output(b"\x1b8X");
        let restored = terminal.render_snapshot(RenderSnapshotRequest::default());
        assert_eq!(ascii_cell(&restored.rows[1], 5), Some('X'));
        assert_eq!(restored.modes.screen_epoch, initial_epoch);
        assert_eq!(restored.grid_epoch, initial_grid_epoch);
    }
}

/// 1049 truly switches the alternate screen, preserving primary content and cursor position; repeated entry does not damage alternate-screen content.
///
/// @author kongweiguang
#[test]
fn supported_1049_switches_screen_preserves_contents_and_reports_state() {
    let mut terminal = engine();
    terminal.process_output(b"main-line");
    terminal.process_output(b"\x1b[2;4H");
    let initial = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(decrqm(&mut terminal, 1049), "\x1b[?1049;2$y");
    assert_eq!(decrqm(&mut terminal, 47), "\x1b[?47;0$y");
    assert_eq!(decrqm(&mut terminal, 1047), "\x1b[?1047;0$y");

    terminal.process_output(b"\x1b[?1049h");
    let entered = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(entered.modes.alternate_screen);
    assert_eq!(
        entered.modes.screen_epoch,
        initial.modes.screen_epoch.wrapping_add(1)
    );
    assert!(entered.grid_epoch > initial.grid_epoch);
    assert_eq!(decrqm(&mut terminal, 1049), "\x1b[?1049;1$y");

    terminal.process_output(b"\x1b[Halt-line");
    let mut alt = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(ascii_cell(&alt.rows[0], 0), Some('a'));
    assert_eq!(decrqm(&mut terminal, 47), "\x1b[?47;0$y");
    assert_eq!(decrqm(&mut terminal, 1047), "\x1b[?1047;0$y");

    // Repeated entry into an already active alternate screen does not switch screens, clear alternate-screen content, or advance any epoch.
    terminal.process_output(b"\x1b[?1049h");
    let repeated = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(repeated.modes.screen_epoch, entered.modes.screen_epoch);
    assert_eq!(repeated.grid_epoch, entered.grid_epoch);
    assert_eq!(ascii_cell(&repeated.rows[0], 0), Some('a'));

    // The exit command of 47/1047 is likewise ignored in the alternate screen and must not switch a 1049 session back to primary.
    terminal.process_output(b"\x1b[?47l\x1b[?1047l");
    alt = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(alt.modes.alternate_screen);
    assert_eq!(alt.modes.screen_epoch, entered.modes.screen_epoch);
    assert_eq!(ascii_cell(&alt.rows[0], 0), Some('a'));

    terminal.process_output(b"\x1b[?1049l");
    let exited = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(!exited.modes.alternate_screen);
    assert_eq!(
        exited.modes.screen_epoch,
        entered.modes.screen_epoch.wrapping_add(1)
    );
    assert!(exited.grid_epoch > entered.grid_epoch);
    assert_eq!(decrqm(&mut terminal, 1049), "\x1b[?1049;2$y");
    assert_eq!(ascii_cell(&exited.rows[0], 0), Some('m'));
    assert_eq!(ascii_cell(&exited.rows[0], 8), Some('e'));
    // The primary cursor is at (row1, col3) before entry and must be restored after exit.
    assert_eq!((exited.cursor.row, exited.cursor.column), (1, 3));

    // Repeated exit from the primary screen does not advance the epoch or affect primary content.
    terminal.process_output(b"\x1b[?1049l");
    let repeated_exit = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(repeated_exit.modes.screen_epoch, exited.modes.screen_epoch);
    assert_eq!(repeated_exit.grid_epoch, exited.grid_epoch);
    assert_eq!(ascii_cell(&repeated_exit.rows[0], 0), Some('m'));
}

/// When one CSI mixes 47/1047/1049 or multiple 1049 parameters, the epoch advances only by the real 1049 switch count.
///
/// @author kongweiguang
#[test]
fn mixed_and_repeated_sequential_switches_advance_only_on_real_1049_transitions() {
    let mut terminal = engine();
    let initial = terminal.render_snapshot(RenderSnapshotRequest::default());

    terminal.process_output(b"\x1b[?47;1049h");
    let entered = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(entered.modes.alternate_screen);
    assert_eq!(
        entered.modes.screen_epoch,
        initial.modes.screen_epoch.wrapping_add(1)
    );

    // Exit then enter in the same block: two real switches, so the epoch must increment twice even if the final mode equals the entry mode.
    terminal.process_output(b"\x1b[?1049l\x1b[?1049h");
    let reentered = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(reentered.modes.alternate_screen);
    assert_eq!(
        reentered.modes.screen_epoch,
        entered.modes.screen_epoch.wrapping_add(2)
    );

    // An exit parameter mixing only 47/1047 does not change the real 1049 state.
    terminal.process_output(b"\x1b[?47;1047l");
    let ignored_exit = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(ignored_exit.modes.alternate_screen);
    assert_eq!(
        ignored_exit.modes.screen_epoch,
        reentered.modes.screen_epoch
    );

    terminal.process_output(b"\x1b[?1047;1049l");
    let exited = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(!exited.modes.alternate_screen);
    assert_eq!(
        exited.modes.screen_epoch,
        reentered.modes.screen_epoch.wrapping_add(1)
    );
}

/// RIS clears both grids and the saved cursor and advances the epoch; DECSTR does not change screen identity or content.
///
/// @author kongweiguang
#[test]
fn ris_resets_both_screens_while_decstr_keeps_screen_state() {
    let mut terminal = engine();
    terminal.process_output(b"main-line\x1b7");
    terminal.process_output(b"\x1b[?1049h\x1b[Halt-line");
    let entered = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(entered.modes.alternate_screen);
    assert_eq!(decrqm(&mut terminal, 1049), "\x1b[?1049;1$y");

    // DECSTR (CSI ! p) neither switches the grid nor clears the alternate screen; screen epoch and content stay stable.
    terminal.process_output(b"\x1b[!p");
    let after_decstr = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(after_decstr.modes.alternate_screen);
    assert_eq!(after_decstr.modes.screen_epoch, entered.modes.screen_epoch);
    assert_eq!(after_decstr.grid_epoch, entered.grid_epoch);
    assert_eq!(ascii_cell(&after_decstr.rows[0], 0), Some('a'));

    terminal.process_output(b"\x1bc");
    let after_ris = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(!after_ris.modes.alternate_screen);
    assert_eq!(
        after_ris.modes.screen_epoch,
        entered.modes.screen_epoch.wrapping_add(1)
    );
    assert!(after_ris.grid_epoch > entered.grid_epoch);
    assert_eq!(decrqm(&mut terminal, 1049), "\x1b[?1049;2$y");
    assert_eq!(decrqm(&mut terminal, 47), "\x1b[?47;0$y");
    assert_eq!(decrqm(&mut terminal, 1047), "\x1b[?1047;0$y");
    assert!(
        after_ris
            .rows
            .iter()
            .all(|row| row.runs.iter().all(|run| run.text.trim().is_empty()))
    );

    // RIS on the primary screen is still a real full reset and must continue advancing the screen and grid epochs; the saved cursor is also cleared.
    terminal.process_output(b"\x1bc");
    let repeated_ris = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(
        repeated_ris.modes.screen_epoch,
        after_ris.modes.screen_epoch.wrapping_add(1)
    );
    assert!(repeated_ris.grid_epoch > after_ris.grid_epoch);
    terminal.process_output(b"\x1b8Q");
    let written = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(ascii_cell(&written.rows[0], 0), Some('Q'));
}

/// ConPTY narrow capability negotiation only recognizes the 1049 the engine truly supports; 47/1047 must not enter or revoke alternate-screen restore eligibility.
///
/// @author kongweiguang
#[test]
fn unsupported_47_and_1047_do_not_touch_conpty_alternate_screen_capability() {
    let make_conpty = || {
        TerminalEngine::new_with_resize_policy(
            SessionId::new(),
            TerminalSize::new(24, 5, 0, 0).expect("positive terminal size"),
            TerminalLimits::default(),
            TerminalResizePolicy::ConPty,
        )
        .expect("bounded conpty engine")
    };
    let signals = b"\x1b[?2004h\x1b[>7u\x1b[?u\x1b]4;0;?\x07";

    let mut unsupported = make_conpty();
    unsupported.process_output(b"\x1b[?47h\x1b[?1047h");
    unsupported.process_output(signals);
    let modes = unsupported.input_modes();
    assert!(!modes.alternate_screen);
    assert!(!modes.conpty_mouse_recovery);

    let mut supported = make_conpty();
    supported.process_output(b"\x1b[?1049h");
    supported.process_output(signals);
    assert!(supported.input_modes().conpty_mouse_recovery);
    // The exit sequence of 47/1047 must not reach a real 1049 session or clear the negotiated restore eligibility.
    supported.process_output(b"\x1b[?47l\x1b[?1047l");
    assert!(supported.input_modes().alternate_screen);
    assert!(supported.input_modes().conpty_mouse_recovery);
}

/// Rebuilding the engine for the same-epoch reconnect must continue and advance the screen epoch, not mistaking the old watermark for a new epoch.
///
/// @author kongweiguang
#[test]
fn reconnect_reset_keeps_screen_epoch_monotonic() {
    let mut terminal = engine();
    terminal.process_output(b"\x1b[?1049h");
    let before = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(before.modes.alternate_screen);

    terminal.reset_for_reconnect().expect("reset engine");
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(!after.modes.alternate_screen);
    assert_eq!(
        after.modes.screen_epoch,
        before.modes.screen_epoch.wrapping_add(1)
    );
    assert_eq!(after.grid_epoch, before.grid_epoch.wrapping_add(1));
}

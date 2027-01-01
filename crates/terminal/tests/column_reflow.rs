//! Column reflow only adjusts visible wrapping, not turning blank history lines into extra blank space above the Shell body.
//!
//! @author kongweiguang

use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
use kerminal_terminal::{
    engine::{TerminalEngine, TerminalLimits, TerminalResizePolicy},
    snapshot::{PlainTextSnapshotRequest, RenderSnapshot, RenderSnapshotRequest},
};

const SHELL_OUTPUT: &[u8] = b"root@pkuai01:~# sss\r\nCommand 'sss' not found, but there are 17 similar ones.\r\nroot@pkuai01:~# \r\nroot@pkuai01:~# \r\nroot@pkuai01:~# ";

/// Fixes a narrow grid so the same error wraps into exactly three lines, avoiding dependence on machine fonts or window size.
fn narrow_terminal() -> TerminalEngine {
    TerminalEngine::new(
        SessionId::new(),
        TerminalSize::new(20, 37, 0, 0).unwrap(),
        TerminalLimits::default(),
    )
    .unwrap()
}

/// Establishes empty history with real newlines, avoiding directly mutating the private grid and bypassing the parser and snapshot cache.
fn shell_with_blank_history(leading_blank_line: bool) -> TerminalEngine {
    let mut terminal = narrow_terminal();
    terminal.process_output("\r\n".repeat(40).as_bytes());
    terminal.process_output(b"\x1b[H");
    if leading_blank_line {
        terminal.process_output(b"\r\n");
    }
    terminal.process_output(SHELL_OUTPUT);
    terminal
}

/// Strips only grid padding at line ends, keeping leading and whole-line whitespace, so the assertion does not hide whitespace itself.
fn row_text(snapshot: &RenderSnapshot, row: usize) -> String {
    snapshot.rows[row]
        .runs
        .iter()
        .map(|run| run.text.as_ref())
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// Reads back both history and body, confirming the fix did not trade away commands or history for the visual result.
fn all_text(terminal: &TerminalEngine) -> String {
    terminal
        .plaintext_snapshot(PlainTextSnapshotRequest {
            include_scrollback: true,
            max_lines: 512,
            max_bytes: Some(64 * 1024),
        })
        .text
        .replace('\n', "")
}

/// Rows freed by wrap merging should be added at the bottom; the original blank history lines remain in history, not appearing before the Shell first line.
#[test]
fn growing_columns_does_not_pull_blank_history_above_shell_output() {
    let mut terminal = shell_with_blank_history(false);
    let before = terminal.render_snapshot(RenderSnapshotRequest::default());
    let text_before = all_text(&terminal);
    assert_eq!(row_text(&before, 0), "root@pkuai01:~# sss");
    assert!(before.history_size >= 2);

    terminal
        .resize(TerminalSize::new(104, 37, 0, 0).unwrap())
        .unwrap();
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());

    assert_eq!(row_text(&after, 0), "root@pkuai01:~# sss");
    assert_eq!(
        row_text(&after, 1),
        "Command 'sss' not found, but there are 17 similar ones."
    );
    assert_eq!(after.history_size, before.history_size);
    assert_eq!(after.cursor.row, before.cursor.row - 2);
    assert_eq!(after.cursor.column, before.cursor.column);
    assert_eq!(all_text(&terminal), text_before);
}

/// The first-line whitespace actively output by the Shell must be preserved; a uniform trim must not remove whitespace caused by history pull-in.
#[test]
fn growing_columns_keeps_explicit_visible_blank_lines() {
    let mut terminal = shell_with_blank_history(true);
    terminal
        .resize(TerminalSize::new(104, 37, 0, 0).unwrap())
        .unwrap();
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());

    assert_eq!(row_text(&after, 0), "");
    assert_eq!(row_text(&after, 1), "root@pkuai01:~# sss");
}

/// With no history, continues moving the cursor by wrapped content, not creating extra history or padding for the new gate.
#[test]
fn growing_columns_without_history_keeps_the_first_line() {
    let mut terminal = narrow_terminal();
    terminal.process_output(SHELL_OUTPUT);
    terminal
        .resize(TerminalSize::new(104, 37, 0, 0).unwrap())
        .unwrap();
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(row_text(&after, 0), "root@pkuai01:~# sss");
    assert_eq!(after.history_size, 0);
    assert_eq!((after.cursor.row, after.cursor.column), (4, 16));
}

/// History with content follows the upstream pull-in behavior; old output must not be erased as whitespace.
#[test]
fn growing_columns_preserves_nonblank_history_rows() {
    let mut terminal = narrow_terminal();
    let history = (0..40)
        .map(|index| format!("H{index:02}\r\n"))
        .collect::<String>();
    terminal.process_output(history.as_bytes());
    terminal.process_output(b"\x1b[H");
    terminal.process_output(SHELL_OUTPUT);
    let before = all_text(&terminal);
    terminal
        .resize(TerminalSize::new(104, 37, 0, 0).unwrap())
        .unwrap();
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(row_text(&after, 0), "H02");
    assert_eq!(row_text(&after, 1), "H03");
    assert_eq!(all_text(&terminal), before);
}

/// A space with a background color is also terminal content; the strict default cell gate must not return it to history as meaningless whitespace.
#[test]
fn growing_columns_preserves_styled_blank_history() {
    let mut terminal = narrow_terminal();
    terminal.process_output("\x1b[44m \r\n".repeat(40).as_bytes());
    terminal.process_output(b"\x1b[0m\x1b[H");
    terminal.process_output(SHELL_OUTPUT);
    terminal.scroll(2);
    let history_row = terminal.render_snapshot(RenderSnapshotRequest::default());
    let expected_style = history_row.rows[0].runs[0].style;
    terminal.scroll(-2);
    let before_history = terminal
        .render_snapshot(RenderSnapshotRequest::default())
        .history_size;
    terminal
        .resize(TerminalSize::new(104, 37, 0, 0).unwrap())
        .unwrap();
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(after.rows[0].runs[0].style, expected_style);
    assert_eq!(after.history_size, before_history - 2);
}

/// Keeps the upstream viewport while the user is reading history, not automatically pushing blank history lines back into the invisible area.
#[test]
fn growing_columns_does_not_reposition_a_scrolled_viewport() {
    let mut terminal = shell_with_blank_history(false);
    terminal.scroll(1);
    let before = all_text(&terminal);
    terminal
        .resize(TerminalSize::new(104, 37, 0, 0).unwrap())
        .unwrap();
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(after.scrollback_offset, 1);
    assert_eq!(row_text(&after, 0), "");
    assert_eq!(after.history_size, 2);
    assert_eq!(all_text(&terminal), before);
}

/// Saved cursor follows DEC screen coordinates; the content movement of the active cursor must not be wrongly applied to another saved point.
#[test]
fn growing_columns_preserves_saved_cursor_screen_coordinates() {
    let mut terminal = shell_with_blank_history(false);
    terminal.process_output(b"\x1b[5;7H\x1b7\x1b[7;17H");
    terminal
        .resize(TerminalSize::new(104, 37, 0, 0).unwrap())
        .unwrap();
    terminal.process_output(b"\x1b8");
    assert_eq!(terminal.diagnostic_cursor_position(), (4, 6));
}

/// The alternate screen does not participate in column reflow; the background primary still keeps text and history under the same safety rule.
#[test]
fn growing_columns_keeps_alternate_screen_and_inactive_primary_separate() {
    let mut terminal = shell_with_blank_history(false);
    let primary_text = all_text(&terminal);
    terminal.process_output(b"\x1b[?1049h\x1b[Halt-screen");
    terminal
        .resize(TerminalSize::new(104, 37, 0, 0).unwrap())
        .unwrap();
    let alternate = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert!(alternate.modes.alternate_screen);
    assert_eq!(row_text(&alternate, 0), "alt-screen");
    terminal.process_output(b"\x1b[?1049l");
    let primary = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(row_text(&primary, 0), "root@pkuai01:~# sss");
    assert_eq!(all_text(&terminal), primary_text);
}

/// Multiple round trips do not accumulate top blank lines or lose history text, including when the cursor line participates in merging.
#[test]
fn repeated_column_reflow_keeps_shell_text_and_does_not_accumulate_blank_rows() {
    let mut terminal = shell_with_blank_history(false);
    let before = all_text(&terminal);
    for width in [104, 20, 104, 20, 104] {
        terminal
            .resize(TerminalSize::new(width, 37, 0, 0).unwrap())
            .unwrap();
        let after = terminal.render_snapshot(RenderSnapshotRequest::default());
        assert!(!row_text(&after, 0).is_empty(), "width {width}");
        assert_eq!(all_text(&terminal), before, "width {width}");
    }
}

/// When the first line is a continuation of a soft-wrapped history line, uses the original path; cell-by-cell identical to the same-stream result after returning to the bottom from reading history.
#[test]
fn growing_columns_keeps_soft_wrap_across_the_history_boundary() {
    let mut active = narrow_terminal();
    let mut reading = narrow_terminal();
    let wrapped_spaces = " ".repeat(20 * 42);
    for terminal in [&mut active, &mut reading] {
        terminal.process_output(wrapped_spaces.as_bytes());
        terminal.process_output(b"\x1b[H");
        terminal.process_output(SHELL_OUTPUT);
    }
    reading.scroll(1);
    for terminal in [&mut active, &mut reading] {
        terminal
            .resize(TerminalSize::new(104, 37, 0, 0).unwrap())
            .unwrap();
        terminal.scroll(-i32::MAX);
    }
    let active = active.render_snapshot(RenderSnapshotRequest::default());
    let reading = reading.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(active.rows, reading.rows);
    assert_eq!(active.cursor, reading.cursor);
    assert_eq!(active.history_size, reading.history_size);
}

/// When the line containing the current cursor is merged, it still lands at the end of the original text and must not move repeatedly due to tail truncation.
#[test]
fn growing_columns_reflows_the_cursor_with_its_own_line() {
    let mut terminal = narrow_terminal();
    terminal.process_output("\r\n".repeat(40).as_bytes());
    terminal.process_output(b"\x1b[Hroot@pkuai01:~# sss\r\n");
    let message = b"Command 'sss' not found, but there are 17 similar ones.";
    terminal.process_output(message);
    let history = terminal
        .render_snapshot(RenderSnapshotRequest::default())
        .history_size;
    terminal
        .resize(TerminalSize::new(104, 37, 0, 0).unwrap())
        .unwrap();
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(row_text(&after, 0), "root@pkuai01:~# sss");
    assert_eq!(
        (after.cursor.row, after.cursor.column),
        (1, message.len() as u16)
    );
    assert_eq!(after.history_size, history);
}

/// In mixed history, returns only the leading default blank lines; line-by-line comparison protects both real history and the Shell hard newline.
#[test]
fn growing_columns_preserves_mixed_history_and_visible_blank_line_order() {
    let mut terminal = narrow_terminal();
    for index in 0..40 {
        if index == 2 {
            terminal.process_output(b"\r\n");
        } else {
            terminal.process_output(format!("H{index:02}\r\n").as_bytes());
        }
    }
    terminal.process_output(b"\x1b[H\x1b[2K\r\n");
    terminal.process_output(SHELL_OUTPUT);
    terminal
        .resize(TerminalSize::new(104, 37, 0, 0).unwrap())
        .unwrap();
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());
    let first_rows: Vec<_> = (0..7).map(|row| row_text(&after, row)).collect();
    assert_eq!(
        first_rows,
        [
            "H03",
            "",
            "root@pkuai01:~# sss",
            "Command 'sss' not found, but there are 17 similar ones.",
            "root@pkuai01:~#",
            "root@pkuai01:~#",
            "root@pkuai01:~#",
        ]
    );
    assert_eq!(after.history_size, 3);
    terminal.scroll(3);
    let history = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(
        (0..4)
            .map(|row| row_text(&history, row))
            .collect::<Vec<_>>(),
        ["H00", "H01", "", "H03"]
    );
}

/// Simultaneous row and column changes still follow each transport row-expansion policy; must not go out of bounds or proliferate when history is full or under two lines.
#[test]
fn simultaneous_row_and_column_growth_respects_saturated_history_limits() {
    for policy in [TerminalResizePolicy::Generic, TerminalResizePolicy::ConPty] {
        for history_limit in [1, 3] {
            for rows in [35, 39] {
                let mut terminal = TerminalEngine::new_with_resize_policy(
                    SessionId::new(),
                    TerminalSize::new(20, 37, 0, 0).unwrap(),
                    TerminalLimits {
                        max_scrollback_lines: history_limit,
                        ..TerminalLimits::default()
                    },
                    policy,
                )
                .unwrap();
                terminal.process_output("\r\n".repeat(40).as_bytes());
                terminal.process_output(b"\x1b[H");
                terminal.process_output(SHELL_OUTPUT);
                let before = all_text(&terminal);
                terminal
                    .resize(TerminalSize::new(104, rows, 0, 0).unwrap())
                    .unwrap();
                let after = terminal.render_snapshot(RenderSnapshotRequest::default());
                let pulled_by_row_growth = if rows > 37 && policy == TerminalResizePolicy::Generic {
                    history_limit.min(2)
                } else {
                    0
                };
                assert_eq!(
                    row_text(&after, pulled_by_row_growth),
                    "root@pkuai01:~# sss",
                    "policy={policy:?}, history={history_limit}, rows={rows}"
                );
                assert_eq!(after.history_size, history_limit - pulled_by_row_growth);
                assert_eq!(after.cursor.row as usize, 4 + pulled_by_row_growth);
                assert_eq!(all_text(&terminal), before);
            }
        }
    }
}

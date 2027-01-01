//! Covers real Alacritty boundaries of select-all on scrollback, active alternate screen, and empty grid.
//!
//! @author kongweiguang

use kerminal_domain::identity::SessionId;
use kerminal_domain::sessions::TerminalSize;
use kerminal_terminal::engine::{TerminalEngine, TerminalLimits};
use kerminal_terminal::snapshot::{
    RenderSnapshotRequest, TerminalPoint, TerminalSelection, TerminalSelectionKind,
};

/// Constructs a small grid, so scroll history and the screen last line can be verified with fixed coordinates.
///
/// @author kongweiguang
fn engine(columns: u16, rows: u16) -> TerminalEngine {
    let size = TerminalSize::new(columns, rows, 0, 0).expect("valid terminal grid");
    TerminalEngine::new(SessionId::new(), size, TerminalLimits::default())
        .expect("bounded terminal grid")
}

/// Select-all covers the primary screen's actual history and screen last line, not a nonexistent grid row after history.
///
/// @author kongweiguang
#[test]
fn selects_primary_scrollback_through_last_screen_row() {
    let mut engine = engine(16, 2);
    engine.process_output(b"first\r\nsecond\r\nthird");

    engine.select_all();

    let snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
    let selection = snapshot.selection.expect("non-empty primary grid selected");
    assert_eq!(selection.kind, TerminalSelectionKind::Character);
    assert!(
        selection.start.line < 0,
        "history begins at a negative grid line"
    );
    assert_eq!(selection.end.line, 1, "last valid row in the two-row grid");
    assert_eq!(selection.start.column, 0);
    assert_eq!(selection.end.column, 15);

    let text = engine.selected_text().expect("selected terminal text");
    assert!(text.contains("first"));
    assert!(text.contains("second"));
    assert!(text.contains("third"));
}

/// An empty grid produces no meaningless full-screen selection; alternate-screen select-all targets only the active grid, not bringing in primary history.
///
/// @author kongweiguang
#[test]
fn empty_grid_clears_selection_and_alternate_screen_is_isolated() {
    let mut empty = engine(16, 2);
    empty.set_selection(Some(TerminalSelection {
        start: TerminalPoint { line: 0, column: 0 },
        end: TerminalPoint { line: 0, column: 0 },
        kind: TerminalSelectionKind::Character,
    }));
    empty.select_all();
    assert!(
        empty
            .render_snapshot(RenderSnapshotRequest::default())
            .selection
            .is_none()
    );

    let mut engine = engine(16, 2);
    engine.process_output(b"primary-old\r\nprimary-new\r\n");
    engine.process_output(b"\x1b[?1049halt-screen");

    engine.select_all();

    let snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(snapshot.modes.alternate_screen);
    let selection = snapshot.selection.expect("alternate screen selected");
    assert_eq!(
        selection.start.line, 0,
        "alternate grid has no primary history"
    );
    assert_eq!(
        selection.end.line, 1,
        "selection ends at its final screen row"
    );
    let text = engine
        .selected_text()
        .expect("selected alternate-screen text");
    assert!(text.contains("alt-screen"));
    assert!(!text.contains("primary-old"));

    engine.process_output(b"\x1b[?1049l");
    let restored = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(!restored.modes.alternate_screen);
}

/// Read-only export keeps scroll history and current screen content, strips trailing blank lines, obeys the byte limit, and does not break the existing selection.
///
/// @author kongweiguang
#[test]
fn export_text_preserves_selection_trims_trailing_blanks_and_respects_budget() {
    let empty = engine(16, 4);
    assert!(empty.export_text(1024).is_empty());

    let mut term = engine(20, 4);
    term.process_output(b"line-1\r\nline-2\r\nline-3\r\nline-4\r\nline-5");
    term.set_selection(Some(TerminalSelection {
        start: TerminalPoint { line: 0, column: 0 },
        end: TerminalPoint { line: 0, column: 3 },
        kind: TerminalSelectionKind::Character,
    }));
    let before_selection = term.selected_text();

    let exported = term.export_text(4096);
    assert_eq!(term.selected_text(), before_selection);
    assert!(exported.contains("line-1"));
    assert!(exported.contains("line-5"));
    assert!(!exported.ends_with('\n'));

    let bounded = term.export_text(14);
    assert!(bounded.len() <= 14);
    assert!(bounded.contains("line-5"));
}

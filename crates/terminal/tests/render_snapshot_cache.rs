//! Row cache regression coverage: keeps the complete snapshot DTO while verifying clean runs are truly reused across revisions.
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_domain::identity::SessionId;
use kerminal_domain::sessions::TerminalSize;
use kerminal_terminal::engine::{TerminalEngine, TerminalLimits};
use kerminal_terminal::snapshot::{
    RenderSnapshot, RenderSnapshotRequest, TerminalColor, TerminalPalette, TerminalPoint,
    TerminalRgb, TerminalSearchRequest, TerminalSelection, TerminalSelectionKind,
};

/// Creates a small real VT grid, keeping cache hits and various invalidation behaviors readable and deterministic.
///
/// @author kongweiguang
fn engine(columns: u16, rows: u16) -> TerminalEngine {
    let size = TerminalSize::new(columns, rows, 0, 0).expect("positive terminal grid");
    TerminalEngine::new(SessionId::new(), size, TerminalLimits::default()).expect("bounded engine")
}

/// Reads the merged UTF-8 text of each row, avoiding tests depending on UI fonts and the renderer.
///
/// @author kongweiguang
fn row_text(snapshot: &RenderSnapshot, row: usize) -> String {
    snapshot.rows[row]
        .runs
        .iter()
        .map(|run| run.text.as_ref())
        .collect::<Vec<_>>()
        .join("")
        .trim_end()
        .to_owned()
}

/// Verifies that when only one row changes at a time, clean rows reuse the original runs Arc and modified rows are reparsed and frozen.
///
/// @author kongweiguang
#[test]
fn partial_damage_rebuilds_only_the_changed_row_runs() {
    let mut engine = engine(16, 3);
    engine.process_output(b"row0\r\nrow1\r\nrow2");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());

    engine.process_output(b"\x1b[2;1Hchanged");
    let after = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });

    assert_eq!(
        after.rows.len(),
        3,
        "snapshot keeps the complete viewport contract"
    );
    assert_eq!(row_text(&after, 1).trim_end(), "changed");
    assert!(Arc::ptr_eq(&before.rows[0].runs, &after.rows[0].runs));
    assert!(!Arc::ptr_eq(&before.rows[1].runs, &after.rows[1].runs));
    assert!(after.dirty_rows.contains(&1));
}

/// Verifies cursor-only updates still use Alacritty's damage row refresh while snapshot cursor and screen text stay in sync.
///
/// @author kongweiguang
#[test]
fn cursor_movement_refreshes_cursor_without_changing_screen_text() {
    let mut engine = engine(16, 2);
    engine.process_output(b"abcdef");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());

    engine.process_output(b"\x1b[1;5H");
    let after = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });

    assert_eq!(after.cursor.column, 4);
    assert!(after.cursor.visible);
    assert_eq!(
        after.cursor_cell.as_ref().map(|cell| cell.text.as_ref()),
        Some("e")
    );
    assert_eq!(row_text(&before, 0), row_text(&after, 0));
    assert!(after.dirty_rows.contains(&0));
}

/// Verifies selection/theme/search metadata changes appear in the snapshot as usual, without rebuilding separate cell runs.
///
/// @author kongweiguang
#[test]
fn selection_palette_and_search_keep_cached_cell_runs() {
    let mut engine = engine(16, 2);
    engine.process_output(b"searchable text");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());

    engine.set_selection(Some(TerminalSelection {
        start: TerminalPoint { line: 0, column: 0 },
        end: TerminalPoint { line: 0, column: 3 },
        kind: TerminalSelectionKind::Character,
    }));
    engine.set_palette(TerminalPalette::with_defaults(
        TerminalRgb::new(0x11, 0x22, 0x33),
        TerminalRgb::new(0x04, 0x05, 0x06),
        TerminalRgb::new(0x77, 0x88, 0x99),
    ));
    let search = engine.search(&TerminalSearchRequest {
        query: "searchable".to_owned(),
        case_sensitive: true,
        regex: false,
        backwards: false,
        max_matches: 4,
    });
    assert!(search.is_ok());

    let after = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });

    assert!(after.selection.is_some());
    assert_eq!(after.palette.foreground, TerminalRgb::new(0x11, 0x22, 0x33));
    assert!(after.dirty_rows.contains(&0));
    assert!(Arc::ptr_eq(&before.rows[0].runs, &after.rows[0].runs));
}

/// Repeatedly applying the same theme palette does not advance revision, nor fake full-screen damage or rebuild semantic cell runs.
///
/// @author kongweiguang
#[test]
fn identical_palette_does_not_advance_revision_or_damage_rows() {
    let mut engine = engine(16, 2);
    engine.process_output(b"stable palette");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());

    engine.set_palette(before.palette);
    let after = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });

    assert_eq!(after.revision, before.revision);
    assert_eq!(after.palette, before.palette);
    assert!(after.dirty_rows.is_empty());
    assert!(Arc::ptr_eq(&before.rows[0].runs, &after.rows[0].runs));
}

/// Actually changing theme color still advances revision once and marks full-screen damage, while semantic colors resolve to the new RGB.
///
/// @author kongweiguang
#[test]
fn changed_palette_advances_revision_damages_all_rows_and_updates_resolved_color() {
    let mut engine = engine(16, 2);
    engine.process_output(b"\x1b[39mX");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());
    let palette = TerminalPalette::with_defaults(
        TerminalRgb::new(0x11, 0x22, 0x33),
        TerminalRgb::new(0x04, 0x05, 0x06),
        TerminalRgb::new(0x77, 0x88, 0x99),
    );

    engine.set_palette(palette);
    let after = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });

    assert_eq!(after.revision, before.revision.wrapping_add(1));
    assert_eq!(after.dirty_rows.as_ref(), &[0, 1]);
    assert_eq!(
        after.palette.resolve(TerminalColor::DefaultForeground),
        palette.foreground
    );
    assert!(Arc::ptr_eq(&before.rows[0].runs, &after.rows[0].runs));
}

/// Verifies OSC override/reset and theme switching share one effective palette; cell runs keep only stable semantic colors.
///
/// @author kongweiguang
#[test]
fn osc_palette_and_theme_changes_keep_effective_colors_consistent() {
    let mut engine = engine(16, 2);
    let default = TerminalPalette::default();
    let base_color = TerminalRgb::new(0x10, 0x20, 0x30);
    let mut base_ansi = default.ansi;
    base_ansi[0] = base_color;
    let base = TerminalPalette::from_ansi(
        default.foreground,
        default.background,
        default.cursor,
        base_ansi,
    );
    engine.set_palette(base);
    engine.process_output(b"\x1b[30mX\r\ncursor");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());
    let original_style = before.rows[0]
        .runs
        .iter()
        .find(|run| run.text.contains('X'))
        .expect("indexed-color glyph exists before OSC override")
        .style
        .foreground;
    assert_eq!(original_style, TerminalColor::Ansi(0));
    assert_eq!(before.palette.resolve(original_style), base_color);

    let override_color = TerminalRgb::new(0x12, 0x34, 0x56);
    engine.process_output(b"\x1b]4;0;rgb:12/34/56\x07");
    let overridden = engine.render_snapshot(RenderSnapshotRequest::default());
    let run = overridden.rows[0]
        .runs
        .iter()
        .find(|run| run.text.contains('X'))
        .expect("ANSI-color glyph remains in grid");

    assert_eq!(
        overridden.palette.resolve(run.style.foreground),
        override_color
    );
    assert_eq!(run.style.foreground, original_style);

    let theme_color = TerminalRgb::new(0x70, 0x80, 0x90);
    let mut theme_ansi = base.ansi;
    theme_ansi[0] = theme_color;
    let theme =
        TerminalPalette::from_ansi(base.foreground, base.background, base.cursor, theme_ansi);
    engine.set_palette(theme);
    let themed = engine.render_snapshot(RenderSnapshotRequest::default());
    let themed_run = themed.rows[0]
        .runs
        .iter()
        .find(|run| run.text.contains('X'))
        .expect("ANSI-color glyph remains after theme change");
    assert_eq!(
        themed.palette.resolve(themed_run.style.foreground),
        override_color
    );
    assert!(Arc::ptr_eq(&overridden.rows[0].runs, &themed.rows[0].runs));

    engine.process_output(b"\x1b]104;0\x07");
    let reset = engine.render_snapshot(RenderSnapshotRequest::default());
    let reset_run = reset.rows[0]
        .runs
        .iter()
        .find(|run| run.text.contains('X'))
        .expect("ANSI-color glyph remains after reset");
    assert_eq!(
        reset.palette.resolve(reset_run.style.foreground),
        theme_color
    );
    assert_eq!(reset_run.style.foreground, original_style);
}

/// Verifies scrolling, resize, and alternate-screen switching do not replay cached content from another viewport or screen.
///
/// @author kongweiguang
#[test]
fn scroll_resize_and_alternate_screen_invalidate_viewport_cache() {
    let mut engine = engine(12, 2);
    engine.process_output(b"first\r\nsecond\r\nthird");
    let bottom = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(row_text(&bottom, 1).contains("third"));

    engine.scroll(1);
    let scrolled = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(bottom.revision),
    });
    assert_eq!(scrolled.scrollback_offset, 1);
    assert!(scrolled.history_size >= scrolled.scrollback_offset);
    assert!(
        scrolled
            .rows
            .iter()
            .any(|row| row_text(&scrolled, usize::from(row.viewport_row)).contains("first"))
    );

    let resized = TerminalSize::new(20, 3, 0, 0).expect("valid resized grid");
    assert!(engine.resize(resized).is_ok());
    let resized_snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(resized_snapshot.size, resized);
    assert_eq!(resized_snapshot.rows.len(), 3);

    engine.process_output(b"\x1b[?1049hALT");
    let alternate = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(alternate.modes.alternate_screen);
    assert!(
        alternate
            .rows
            .iter()
            .any(|row| row_text(&alternate, usize::from(row.viewport_row)).contains("ALT"))
    );
    assert!(
        !alternate
            .rows
            .iter()
            .any(|row| row_text(&alternate, usize::from(row.viewport_row)).contains("first"))
    );

    engine.process_output(b"\x1b[?1049l");
    let main = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(!main.modes.alternate_screen);
    assert!(
        main.rows
            .iter()
            .any(|row| row_text(&main, usize::from(row.viewport_row)).contains("third"))
    );
}

/// A viewport that has left the bottom keeps the same reading anchor during continuous output; snapshot refresh only reads the engine's current offset.
///
/// @author kongweiguang
#[test]
fn scrolled_snapshot_stays_anchored_while_output_continues() {
    let mut engine = engine(16, 2);
    engine.process_output(b"line-0\r\nline-1\r\nline-2\r\nline-3");

    engine.scroll(1);
    let paused = engine.render_snapshot(RenderSnapshotRequest::default());
    let paused_rows = paused
        .rows
        .iter()
        .map(|row| row_text(&paused, usize::from(row.viewport_row)))
        .collect::<Vec<_>>();
    assert_eq!(paused.scrollback_offset, 1);

    engine.process_output(b"\r\nline-4");
    let after_output = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(paused.revision),
    });

    assert!(after_output.scrollback_offset > paused.scrollback_offset);
    assert_eq!(
        after_output
            .rows
            .iter()
            .map(|row| row_text(&after_output, usize::from(row.viewport_row)))
            .collect::<Vec<_>>(),
        paused_rows,
        "Alacritty's increased offset must keep the previously visible lines anchored"
    );
}

/// Verifies that after damage, wide characters, combining characters, and OSC 8 hyperlinks are rebuilt from the current cells rather than hitting old runs.
///
/// @author kongweiguang
#[test]
fn damaged_wide_combining_and_hyperlink_cells_are_rebuilt() {
    let mut engine = engine(16, 2);
    engine.process_output(b"\x1b]8;;https://old.example\x1b\\");
    engine.process_output("界e\u{301}".as_bytes());
    engine.process_output(b"\x1b]8;;\x1b\\");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(row_text(&before, 0), "界e\u{301}");

    engine.process_output(b"\r\x1b]8;;https://new.example\x1b\\");
    engine.process_output("猫o\u{301}".as_bytes());
    engine.process_output(b"\x1b]8;;\x1b\\");
    let after = engine.render_snapshot(RenderSnapshotRequest::default());

    assert_eq!(row_text(&after, 0), "猫o\u{301}");
    let run = after.rows[0]
        .runs
        .iter()
        .find(|run| !run.text.is_empty())
        .expect("updated linked glyph run");
    assert_eq!(run.cell_spans[0].column_range, 0..2);
    assert_eq!(run.cell_spans[1].column_range, 2..3);
    assert_eq!(
        run.hyperlink.as_ref().map(|link| link.uri.as_ref()),
        Some("https://new.example")
    );
    assert!(!Arc::ptr_eq(&before.rows[0].runs, &after.rows[0].runs));
}

/// Verifies a steady-state 0-dirty-row snapshot directly reuses the frozen rows/prompt_markers/dirty_rows Arc, and `render_snapshot_if_changed` short-circuits to None.
///
/// @author kongweiguang
#[test]
fn steady_state_snapshot_reuses_frozen_arcs_and_short_circuits() {
    let mut engine = engine(20, 4);
    engine.process_output(b"\x1b]133;A\x07hello\r\nworld");
    let first = engine.render_snapshot(RenderSnapshotRequest::default());
    let second = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(first.revision),
    });
    let third = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(first.revision),
    });

    assert!(Arc::ptr_eq(&first.rows, &second.rows));
    assert!(Arc::ptr_eq(&second.rows, &third.rows));
    assert!(Arc::ptr_eq(&first.prompt_markers, &second.prompt_markers));
    assert!(Arc::ptr_eq(&second.dirty_rows, &third.dirty_rows));
    assert!(second.dirty_rows.is_empty());
    assert!(engine.render_snapshot_if_changed(first.revision).is_none());

    engine.process_output(b"!");
    let updated = engine
        .render_snapshot_if_changed(first.revision)
        .expect("changed revision produces snapshot");
    assert!(updated.revision > first.revision);
    assert!(!Arc::ptr_eq(&third.rows, &updated.rows));
    assert!(Arc::ptr_eq(&third.rows[0].runs, &updated.rows[0].runs));
    assert!(!Arc::ptr_eq(&third.rows[1].runs, &updated.rows[1].runs));
}

/// Verifies empty output does not advance revision or invalidate the steady-state cache; a malformed DCS resumes protocol tracking after CAN/SUB.
///
/// @author kongweiguang
#[test]
fn empty_output_is_noop_and_malformed_dcs_recovers_on_cancel() {
    let mut engine = engine(20, 3);
    engine.process_output(b"hello");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());
    let _ = engine.process_output(&[]);
    assert_eq!(engine.revision(), before.revision);
    assert!(engine.render_snapshot_if_changed(before.revision).is_none());

    // After an unclosed DCS terminates with CAN (0x18), subsequent alternate-screen switches must be correctly tracked by CursorStyleTracker.
    let initial_epoch = engine.input_modes().screen_epoch;
    engine.process_output(b"\x1bPqbroken-dcs\x18\x1b[?1049h");
    assert!(engine.input_modes().alternate_screen);
    assert_ne!(engine.input_modes().screen_epoch, initial_epoch);
}

/// Verifies O(1) cursor_cell index reading correctly falls back from a wide-character trailing spacer to the left base glyph.
///
/// @author kongweiguang
#[test]
fn direct_cursor_cell_handles_wide_char_and_spacer() {
    let mut engine = engine(12, 2);
    engine.process_output("界x".as_bytes());
    // Moves the cursor to column 2 of the wide character (WIDE_CHAR_SPACER, 1-based column 2).
    engine.process_output(b"\x1b[1;2H");
    let snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
    let cursor_cell = snapshot.cursor_cell.expect("visible cursor cell");
    assert_eq!(cursor_cell.text.as_ref(), "界");
    assert_eq!(cursor_cell.columns, 2);
    assert_eq!(cursor_cell.start_column, 0);
}

/// Verifies the binary-search span table still returns accurate QuickSelect cell ranges on rows containing wide characters.
///
/// @author kongweiguang
#[test]
fn quick_select_maps_wide_prefix_coordinates_accurately() {
    let mut engine = engine(40, 2);
    engine.process_output("中文 https://example.com/ok".as_bytes());
    let snapshot = engine.render_snapshot(RenderSnapshotRequest::default());
    let hits = kerminal_terminal::quick_select::find_quick_select(&snapshot)
        .expect("quick select succeeds");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].text, "https://example.com/ok");
    // Two wide characters plus a space = 2*2 + 1 = 5 columns.
    assert_eq!(hits[0].range.start.column, 5);
    assert_eq!(
        hits[0].range.end.column,
        5 + "https://example.com/ok".len() as u16
    );
}

/// Verifies that when a drag gesture enters the tombstone and clears the selection, it advances revision and makes `render_snapshot_if_changed` return a new snapshot.
///
/// @author kongweiguang
#[test]
fn selection_tombstone_advances_revision_and_invalidates_snapshot_cache() {
    let mut engine = engine(16, 3);
    engine.process_output(b"alpha beta");
    let gesture_id = 77;
    assert!(engine.update_selection_gesture(
        gesture_id,
        TerminalSelection {
            start: TerminalPoint { line: 0, column: 0 },
            end: TerminalPoint { line: 0, column: 4 },
            kind: TerminalSelectionKind::Character,
        },
    ));
    let before = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(before.selection.is_some());
    assert!(engine.render_snapshot_if_changed(before.revision).is_none());

    // clear_history increments grid_epoch, so a later same gesture_id enters the anchor_epoch_stale tombstone path;
    // first recreate an uncleared selection to verify the tombstone itself advances revision and refreshes the cache.
    engine.clear_history();
    let after_clear = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(after_clear.selection.is_none());

    let next_gesture = 78;
    assert!(engine.update_selection_gesture(
        next_gesture,
        TerminalSelection {
            start: TerminalPoint { line: 0, column: 0 },
            end: TerminalPoint { line: 0, column: 3 },
            kind: TerminalSelectionKind::Character,
        },
    ));
    let selected = engine.render_snapshot(RenderSnapshotRequest::default());
    assert!(selected.selection.is_some());
    // Simulates history trimming invalidating the selection while the old gesture continues: the engine must clear the selection and advance revision.
    engine.set_scrollback_limit(0);
    engine.process_output(b"line1\r\nline2\r\nline3\r\nline4\r\nline5");
    let after_scroll = engine.render_snapshot(RenderSnapshotRequest::default());
    let _ = engine.update_selection_gesture(
        next_gesture,
        TerminalSelection {
            start: TerminalPoint { line: 0, column: 0 },
            end: TerminalPoint { line: 0, column: 3 },
            kind: TerminalSelectionKind::Character,
        },
    );
    let updated = engine
        .render_snapshot_if_changed(after_scroll.revision)
        .expect("tombstone must advance revision and invalidate cache");
    assert!(updated.revision > after_scroll.revision);
    assert!(updated.selection.is_none());
}

/// Verifies an explicit `scroll(1)` at the zero-history boundary still advances revision (receipt contract), while reusing the row cache to avoid a full-screen rebuild.
///
/// @author kongweiguang
#[test]
fn scroll_at_boundary_advances_revision_while_reusing_cached_rows() {
    let mut engine = engine(16, 3);
    engine.process_output(b"empty-history");
    let before = engine.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(before.scrollback_offset, 0);

    engine.scroll(1);
    let after = engine.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });

    assert!(after.revision > before.revision);
    assert_eq!(after.scrollback_offset, 0);
    assert!(after.dirty_rows.is_empty());
    assert!(Arc::ptr_eq(&before.rows, &after.rows));
}

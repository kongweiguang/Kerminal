//! Contract regression for terminal protocol, command index, copy mode, and visible text hints.
//!
//! @author kongweiguang

use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
use kerminal_terminal::{
    CopyModeAction, CopyModeKey, CopyModeSelectionMode, CopyModeState, QuickSelectFilter,
    QuickSelectKind, TerminalEngine, TerminalHostEvent, TerminalLimits, filter_quick_select,
    find_quick_select,
    snapshot::{
        RenderSnapshot, RenderSnapshotRequest, TerminalPoint, TerminalSelection,
        TerminalSelectionKind,
    },
};

/// Uses a real parser and a small grid, so scrolling and coordinate invalidation can be reproduced with fixed input.
///
/// @author kongweiguang
fn engine(columns: u16, rows: u16) -> TerminalEngine {
    TerminalEngine::new(
        SessionId::new(),
        TerminalSize::new(columns, rows, 0, 0).unwrap(),
        TerminalLimits::default(),
    )
    .unwrap()
}

/// Snapshot reads do not modify the viewport, so the test can separate scroll actions from coordinate queries.
///
/// @author kongweiguang
fn snapshot(engine: &mut TerminalEngine) -> RenderSnapshot {
    engine.render_snapshot(RenderSnapshotRequest::default())
}

/// Cross-chunk OSC, truncation, and control character cleanup keep notifications and real VT host callbacks in order.
///
/// @author kongweiguang
#[test]
fn notification_protocol_is_bounded_fragmented_and_ordered() {
    let mut term = engine(30, 4);
    assert!(term.process_output(b"\x1b]9;part").host_events.is_empty());
    let output = term.process_output(
        b"ial\x07\x1b]52;c;aGk=\x07\x1b]9;4;1;50\x07\x1b]9;\x07\x1b]777;notify;;body;extra\x1b\\",
    );
    assert!(matches!(&output.host_events[..], [
        TerminalHostEvent::DesktopNotification { title: None, body },
        TerminalHostEvent::ClipboardStore { text, .. },
        TerminalHostEvent::DesktopNotification { title: None, body: second },
    ] if body == "partial" && text == "hi" && second == "body;extra"));

    let payload = format!(
        "\x1b]777;notify;{}\u{0085}ignored;{}\tend\x07",
        "猫".repeat(140),
        "界".repeat(520)
    );
    let output = term.process_output(payload.as_bytes());
    assert!(
        matches!(&output.host_events[..], [TerminalHostEvent::DesktopNotification { title: Some(title), body }] if title.chars().count() == 128 && body.chars().count() == 512 && !title.chars().any(char::is_control) && !body.chars().any(char::is_control))
    );
    let empty = term.process_output(b"\x1b]777;notify;title;\x07");
    assert!(
        matches!(&empty.host_events[..], [TerminalHostEvent::DesktopNotification { title: Some(title), body }] if title == "title" && body.is_empty())
    );
}

/// Multiple commands in the same PTY block must be recorded at their respective VT cursor positions; output capture is unaffected by splitting.
///
/// @author kongweiguang
#[test]
fn prompt_navigation_and_completed_output_follow_wire_positions() {
    let mut term = engine(20, 3);
    term.process_output(b"\x1b]133;A\x07p1\x1b]133;C\x07one\x1b]133;D;0\x07\r\n\x1b]133;A\x07p2\x1b]133;C\x07two\x1b]133;D;3\x07\r\n\x1b]133;A\x07p3\x1b]133;C\x07three\x1b]133;D;7\x07\r\n\x1b]133;A\x07p4");
    let view = snapshot(&mut term);
    let markers = &view.prompt_markers;
    assert_eq!(markers.len(), 4);
    assert_eq!(
        markers
            .iter()
            .map(|m| (m.absolute_line, m.exit_code))
            .collect::<Vec<_>>(),
        vec![(-1, Some(0)), (0, Some(3)), (1, Some(7)), (2, None)]
    );
    assert_eq!(term.last_command_output(99).as_deref(), Some("three"));
    assert_eq!(term.previous_prompt_scroll_offset(), Some(1));
    term.scroll_to_offset(1);
    assert_eq!(term.next_prompt_scroll_offset(), Some(0));
    assert_eq!(term.previous_prompt_scroll_offset(), None);
    term.scroll_to_offset(0);
    term.process_output("\x1b]133;C\x07猫x\x1b]133;D;0\x07".as_bytes());
    assert_eq!(term.last_command_output(2).as_deref(), Some(""));
    assert_eq!(term.last_command_output(4).as_deref(), Some("猫x"));
    term.process_output(b"\x1b]133;C\x07unfinished");
    assert_eq!(term.last_command_output(99).as_deref(), Some("猫x"));
}

/// Old markers that were trimmed, reordered, or reconnected cannot map to new lines; the marker count also cannot exceed the fixed budget.
///
/// @author kongweiguang
#[test]
fn prompt_history_is_bounded_and_invalidated_by_grid_changes() {
    let mut term = engine(12, 3);
    term.set_scrollback_limit(5);
    for _ in 0..300 {
        term.process_output(b"\x1b]133;A\x07p\r\n");
    }
    let view = snapshot(&mut term);
    assert!(view.prompt_markers.len() <= 8);
    assert!(
        view.prompt_markers
            .iter()
            .all(|marker| marker.absolute_line >= -(view.history_size as i64))
    );
    term.resize(TerminalSize::new(13, 3, 0, 0).unwrap())
        .unwrap();
    assert!(snapshot(&mut term).prompt_markers.is_empty());
    term.process_output(b"\x1b]133;A\x07");
    term.reset_for_reconnect().unwrap();
    assert!(snapshot(&mut term).prompt_markers.is_empty());
    assert_eq!(term.last_command_output(32), None);
}

/// Even if all prompts fall on the same visible row, the index must keep the hard limit of 256 entries.
///
/// @author kongweiguang
#[test]
fn prompt_index_has_a_fixed_capacity_without_scrollback() {
    let mut term = engine(20, 3);
    for _ in 0..300 {
        term.process_output(b"\x1b]133;A\x07");
    }
    assert_eq!(snapshot(&mut term).prompt_markers.len(), 256);
}

/// Clearing the screen also clears history and advances the coordinate epoch; selection, cache, and incremental damage must not keep old state.
///
/// @author kongweiguang
#[test]
fn clear_history_resets_grid_selection_markers_and_damage() {
    let mut term = engine(12, 2);
    term.process_output(b"\x1b]133;A\x07one\r\ntwo\r\nthree");
    term.set_selection(Some(TerminalSelection {
        start: TerminalPoint {
            line: -1,
            column: 0,
        },
        end: TerminalPoint { line: 0, column: 1 },
        kind: TerminalSelectionKind::Character,
    }));
    term.scroll_to_offset(1);
    let before = snapshot(&mut term);
    assert!(before.history_size > 0);
    term.clear_history();
    let after = term.render_snapshot(RenderSnapshotRequest {
        since_revision: Some(before.revision),
    });
    assert!(after.grid_epoch > before.grid_epoch);
    assert!(after.revision > before.revision);
    assert_eq!(after.history_size, 0);
    assert_eq!(after.scrollback_offset, 0);
    assert!(after.prompt_markers.is_empty());
    assert_eq!(after.selection, None);
    assert_eq!(after.dirty_rows.as_ref(), &[0, 1]);
    assert!(
        after
            .rows
            .iter()
            .flat_map(|row| row.runs.iter())
            .all(|run| run.text.trim().is_empty())
    );
}

/// While the alternate screen is active, also clear the hidden primary screen's scroll history, without switching screens or losing the primary cursor.
///
/// @author kongweiguang
#[test]
fn clear_history_purges_primary_history_while_alternate_screen_is_active() {
    let mut term = engine(12, 2);
    term.process_output(b"one\r\ntwo\r\nthree");
    let original = snapshot(&mut term);
    assert!(original.history_size > 0);
    term.process_output(b"\x1b[?1049halt text");
    term.clear_history();
    let alternate = snapshot(&mut term);
    assert!(alternate.modes.alternate_screen);
    term.process_output(b"\x1b[?1049l");
    let primary = snapshot(&mut term);
    assert_eq!(primary.history_size, 0);
    assert_eq!(primary.cursor.row, original.cursor.row);
    assert_eq!(primary.cursor.column, original.cursor.column);
}

/// Vi cursor, word boundaries, three selection types, and copy/exit all use pure state and terminal selection coordinates.
///
/// @author kongweiguang
#[test]
fn copy_mode_moves_selects_and_copies_without_ui() {
    let mut term = engine(24, 3);
    term.process_output(b"  alpha beta");
    let view = snapshot(&mut term);
    let mut mode = CopyModeState::new(&view);
    assert_eq!(
        mode.handle_key(CopyModeKey::Character('0'), &view),
        CopyModeAction::MoveCursor
    );
    mode.handle_key(CopyModeKey::Character('^'), &view);
    assert_eq!(mode.cursor().column, 2);
    mode.handle_key(CopyModeKey::Character('w'), &view);
    assert_eq!(mode.cursor().column, 8);
    mode.handle_key(CopyModeKey::Character('e'), &view);
    assert_eq!(mode.cursor().column, 11);
    mode.handle_key(CopyModeKey::Character('b'), &view);
    assert_eq!(mode.cursor().column, 8);
    assert!(matches!(
        mode.handle_key(CopyModeKey::Character('v'), &view),
        CopyModeAction::UpdateSelection(Some(_))
    ));
    assert_eq!(mode.selection_mode(), CopyModeSelectionMode::Character);
    assert!(matches!(
        mode.handle_key(CopyModeKey::Right, &view),
        CopyModeAction::UpdateSelection(Some(_))
    ));
    assert!(matches!(
        mode.handle_key(CopyModeKey::Character('V'), &view),
        CopyModeAction::UpdateSelection(Some(TerminalSelection {
            kind: TerminalSelectionKind::Line,
            ..
        }))
    ));
    assert!(matches!(
        mode.handle_key(CopyModeKey::Control('v'), &view),
        CopyModeAction::UpdateSelection(Some(TerminalSelection {
            kind: TerminalSelectionKind::Block,
            ..
        }))
    ));
    assert!(matches!(
        mode.handle_key(CopyModeKey::Enter, &view),
        CopyModeAction::CopyAndExit(TerminalSelection {
            kind: TerminalSelectionKind::Block,
            ..
        })
    ));
    assert_eq!(
        mode.handle_key(CopyModeKey::Character('l'), &view),
        CopyModeAction::Exit
    );
}

/// The caller performs absolute scroll actions; epoch changes and trimmed anchors must abort the old copy session.
///
/// @author kongweiguang
#[test]
fn copy_mode_scroll_and_stale_coordinates_are_explicit() {
    let mut term = engine(10, 2);
    term.process_output(b"one\r\ntwo\r\nthree\r\nfour");
    let view = snapshot(&mut term);
    let mut mode = CopyModeState::new(&view);
    assert_eq!(
        mode.handle_key(CopyModeKey::Character('g'), &view),
        CopyModeAction::ScrollTo(view.history_size)
    );
    term.scroll_to_offset(view.history_size);
    let scrolled = snapshot(&mut term);
    assert_eq!(
        mode.handle_key(CopyModeKey::Character('G'), &scrolled),
        CopyModeAction::ScrollTo(0)
    );
    term.clear_history();
    assert_eq!(
        mode.handle_key(CopyModeKey::Character('h'), &snapshot(&mut term)),
        CopyModeAction::Exit
    );
}

/// A single word motion crossing the viewport keeps the scan state; after scrolling it can continue the same forward or backward motion.
///
/// @author kongweiguang
#[test]
fn copy_mode_resumes_word_motion_across_viewports() {
    let mut term = engine(10, 2);
    term.process_output(b"one\r\ntwo\r\nthree\r\nfour");
    term.scroll_to_offset(2);
    let first = snapshot(&mut term);
    let mut mode = CopyModeState::new(&first);
    mode.handle_key(CopyModeKey::Character('0'), &first);
    assert_eq!(
        mode.handle_key(CopyModeKey::Character('w'), &first),
        CopyModeAction::ScrollTo(1)
    );
    term.scroll_to_offset(1);
    let second = snapshot(&mut term);
    mode.resume(&second);
    assert_eq!(mode.cursor(), TerminalPoint { line: 0, column: 0 });
    assert_eq!(
        mode.handle_key(CopyModeKey::Character('b'), &second),
        CopyModeAction::ScrollTo(2)
    );
    term.scroll_to_offset(2);
    let third = snapshot(&mut term);
    mode.resume(&third);
    assert_eq!(
        mode.cursor(),
        TerminalPoint {
            line: -1,
            column: 0
        }
    );
    assert_eq!(mode.resume(&third), CopyModeAction::None);
}

/// A high-priority URL is not split by a path or hash; other entities validate authenticity and deduplicate duplicate content.
///
/// @author kongweiguang
#[test]
fn quick_select_detects_distinct_entities_and_resolves_overlaps() {
    let mut term = engine(100, 6);
    term.process_output(b"https://example.org/a/deadbee https://example.org/a/deadbee\r\n./src/main.rs /tmp/log C:\\work\\file.txt\r\n192.168.1.1 999.2.3.4 1234567 deadbee\r\n550e8400-e29b-41d4-a716-446655440000");
    let hits = find_quick_select(&snapshot(&mut term)).unwrap();
    for (kind, text) in [
        (QuickSelectKind::Url, "https://example.org/a/deadbee"),
        (QuickSelectKind::Path, "./src/main.rs"),
        (QuickSelectKind::Path, "/tmp/log"),
        (QuickSelectKind::Path, "C:\\work\\file.txt"),
        (QuickSelectKind::Ipv4, "192.168.1.1"),
        (QuickSelectKind::GitCommitHash, "deadbee"),
        (
            QuickSelectKind::Uuid,
            "550e8400-e29b-41d4-a716-446655440000",
        ),
    ] {
        assert!(
            hits.iter().any(|hit| hit.kind == kind && hit.text == text),
            "missing {kind:?} {text}: {hits:?}"
        );
    }
    assert_eq!(
        hits.iter()
            .filter(|hit| hit.kind == QuickSelectKind::Url)
            .count(),
        1
    );
    assert!(
        !hits.iter().any(|hit| hit.text == "1234567"
            || hit.text == "999.2.3.4"
            || hit.text == "/a/deadbee")
    );
}

/// Wide characters and cross-style soft wraps use the original cell span; the match range must not degrade to UTF-8 byte columns.
///
/// @author kongweiguang
#[test]
fn quick_select_maps_wrapped_url_after_wide_characters() {
    let mut term = engine(16, 4);
    term.process_output("猫 \x1b[31mhttps://example.com/path\x1b[0m".as_bytes());
    let hits = find_quick_select(&snapshot(&mut term)).unwrap();
    let url = hits
        .iter()
        .find(|hit| hit.kind == QuickSelectKind::Url)
        .unwrap();
    assert_eq!(url.text, "https://example.com/path");
    assert_eq!(url.range.start, TerminalPoint { line: 0, column: 3 });
    assert_eq!(
        url.range.end,
        TerminalPoint {
            line: 1,
            column: 11
        }
    );
}

/// When a wide character cannot fit at the line end, the placeholder cell is not URL content and must not truncate the cross-line match.
///
/// @author kongweiguang
#[test]
fn quick_select_skips_leading_wide_spacer_on_wrap() {
    let mut term = engine(12, 4);
    term.process_output("https://abc界/path".as_bytes());
    let hits = find_quick_select(&snapshot(&mut term)).unwrap();
    let url = hits
        .iter()
        .find(|hit| hit.kind == QuickSelectKind::Url)
        .unwrap();
    assert_eq!(url.text, "https://abc界/path");
    assert_eq!(url.range.start, TerminalPoint { line: 0, column: 0 });
    assert_eq!(url.range.end, TerminalPoint { line: 1, column: 7 });
}

/// Even if the visible area contains more entities, only 128 prefix-conflict-free two-letter hints are assigned.
///
/// @author kongweiguang
#[test]
fn quick_select_limits_large_visible_batches() {
    let mut term = engine(100, 20);
    let payload = (1..=150)
        .map(|i| format!("10.0.0.{i} "))
        .collect::<String>();
    term.process_output(payload.as_bytes());
    let hits = find_quick_select(&snapshot(&mut term)).unwrap();
    assert_eq!(hits.len(), 128);
    assert!(hits.iter().all(|hit| hit.hint.len() == 2));
}

/// Over 26 entries all use two letters, ensuring no label is a prefix of another.
///
/// @author kongweiguang
#[test]
fn quick_select_labels_are_prefix_free_and_filterable() {
    let mut term = engine(120, 20);
    for row in 0..15 {
        term.process_output(format!("10.0.{row}.1 10.0.{row}.2\r\n").as_bytes());
    }
    let hits = find_quick_select(&snapshot(&mut term)).unwrap();
    assert_eq!(hits.len(), 30);
    assert!(hits.iter().all(|hit| hit.hint.len() == 2));
    assert_eq!(hits[0].hint, "aa");
    assert_eq!(hits[26].hint, "ba");
    assert!(
        matches!(filter_quick_select(&hits, "a"), QuickSelectFilter::Candidates(items) if items.len() == 26)
    );
    assert!(
        matches!(filter_quick_select(&hits, "ba"), QuickSelectFilter::Exact(item) if item.hint == "ba")
    );
    assert!(
        matches!(filter_quick_select(&hits, "z"), QuickSelectFilter::Candidates(items) if items.is_empty())
    );
}

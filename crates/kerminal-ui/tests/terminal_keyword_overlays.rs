//! The key terms cover the contract, verifying UTF-8, wide characters, soft line wrapping, and the priority of the first rule.
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_core::model::identity::SessionId;
use kerminal_core::model::sessions::TerminalSize;
use kerminal_core::preferences::{
    TerminalKeywordHighlightMatchMode, TerminalKeywordHighlightRule,
    TerminalKeywordHighlightSettings, TerminalKeywordHighlightStyle,
};
use kerminal_terminal::snapshot::{
    RenderSnapshot, TerminalAttributes, TerminalColor, TerminalCursor, TerminalCursorShape,
    TerminalModes, TerminalPalette, TerminalPoint, TerminalRow, TerminalRun, TerminalStyle,
    TerminalTextCellSpan, UnderlineStyle,
};
use kerminal_ui::features::terminal_tools::KeywordOverlayProjector;

/// Use the actual cell span to determine the width of the terminal column. The test does not rely on guessing the column width based on the number of Unicode characters.
fn test_row(line: i64, wrapped: bool, text: &str, spans: Vec<TerminalTextCellSpan>) -> TerminalRow {
    let end_column = spans
        .iter()
        .map(|span| span.column_range.end)
        .max()
        .unwrap_or_default();
    test_row_with_runs(line, wrapped, vec![test_run(0, end_column, text, spans)])
}

/// Place multiple runs of the same style into the same logical line, so that tests that cross the boundaries between these runs can be reused.
fn test_row_with_runs(line: i64, wrapped: bool, runs: Vec<TerminalRun>) -> TerminalRow {
    TerminalRow {
        viewport_row: 0,
        absolute_line: line,
        wrapped,
        runs: Arc::from(runs),
    }
}

/// Create a test run with real column boundaries. The test pattern should not change the text positions at all.
fn test_run(
    start_column: u16,
    end_column: u16,
    text: &str,
    spans: Vec<TerminalTextCellSpan>,
) -> TerminalRun {
    TerminalRun {
        start_column,
        end_column,
        text: Arc::from(text),
        cell_spans: Arc::from(spans),
        style: TerminalStyle {
            foreground: TerminalColor::DefaultForeground,
            background: TerminalColor::DefaultBackground,
            underline_color: None,
            attributes: TerminalAttributes {
                underline: UnderlineStyle::None,
                ..TerminalAttributes::default()
            },
        },
        hyperlink: None,
    }
}

/// Construct a snapshot that contains no directories; fix the coordinate generation so that keyword tests only cover cache keys and sessions.
///
/// @author kongweiguang
fn test_snapshot(rows: Vec<TerminalRow>) -> RenderSnapshot {
    RenderSnapshot {
        session_id: SessionId::parse("keyword-test-session").expect("fixture id is valid"),
        revision: 7,
        size: TerminalSize::new(80, 24, 0, 0).expect("fixture size is valid"),
        scrollback_offset: 0,
        scroll_origin: 0,
        grid_epoch: 0,
        history_size: 0,
        title: None,
        current_working_directory: None,
        cursor: TerminalCursor {
            row: 0,
            column: 0,
            shape: TerminalCursorShape::Block,
            blink_from_terminal: false,
            blinking: false,
            visible: false,
            style_from_terminal: false,
        },
        cursor_cell: None,
        modes: TerminalModes::default(),
        palette: TerminalPalette::default(),
        rows: Arc::from(rows),
        dirty_rows: Arc::from([]),
        selection: None,
        search_matches: Arc::from([]),
        prompt_markers: Default::default(),
    }
}

/// Establish a composite single rule setting, retaining the application layer rules for generating contracts.
fn rule(pattern: &str, mode: TerminalKeywordHighlightMatchMode) -> TerminalKeywordHighlightRule {
    let mut rule = TerminalKeywordHighlightRule::new(pattern, "fixture");
    rule.match_mode = mode;
    rule
}

/// The three UTF-8 bytes of a wide character must project onto the two-column span reported by the engine.
#[test]
fn wide_character_uses_engine_cell_span() {
    let row = test_row(
        10,
        false,
        "界",
        vec![TerminalTextCellSpan {
            byte_range: 0..3,
            column_range: 3..5,
        }],
    );
    let snapshot = test_snapshot(vec![row]);
    let mut settings = TerminalKeywordHighlightSettings::default();
    let mut keyword = rule("界", TerminalKeywordHighlightMatchMode::Literal);
    keyword.style = TerminalKeywordHighlightStyle::Blue;
    settings.rules.push(keyword);
    let mut projector = KeywordOverlayProjector::default();

    projector
        .update(settings, false)
        .expect("literal rule compiles");
    let matches = projector.project(&snapshot);

    assert_eq!(matches.len(), 1);
    assert_eq!(
        matches[0].range,
        TerminalPoint {
            line: 10,
            column: 3
        }..TerminalPoint {
            line: 10,
            column: 5
        }
    );
}

/// The same settings will not be recompiled, and the cache will not become invalid. This helps prevent additional rendering operations when the Root’s settings are synchronized at each frame.
#[test]
fn identical_rule_update_reports_no_projection_change() {
    let snapshot = test_snapshot(vec![test_row(
        11,
        false,
        "ERROR",
        vec![TerminalTextCellSpan {
            byte_range: 0..5,
            column_range: 0..5,
        }],
    )]);
    let mut settings = TerminalKeywordHighlightSettings::default();
    settings
        .rules
        .push(rule("ERROR", TerminalKeywordHighlightMatchMode::Literal));
    let mut projector = KeywordOverlayProjector::default();

    assert!(
        projector
            .update(settings.clone(), true)
            .expect("first literal rule compile")
    );
    let before = projector.project(&snapshot);
    assert!(
        !projector
            .update(settings, true)
            .expect("identical settings reuse compiled rules")
    );
    let after = projector.project(&snapshot);

    assert_eq!(before.len(), 1);
    assert!(Arc::ptr_eq(&before, &after));
}

/// Compilation failed. No valid rules or caches can be overwritten. A security error occurred due to the reuse of the same invalid input, and no recompilation was performed.
#[test]
fn invalid_rule_keeps_last_valid_projection_and_cached_error() {
    let snapshot = test_snapshot(vec![test_row(
        12,
        false,
        "ERROR",
        vec![TerminalTextCellSpan {
            byte_range: 0..5,
            column_range: 0..5,
        }],
    )]);
    let mut settings = TerminalKeywordHighlightSettings::default();
    settings
        .rules
        .push(rule("ERROR", TerminalKeywordHighlightMatchMode::Literal));
    let mut projector = KeywordOverlayProjector::default();
    assert!(
        projector
            .update(settings.clone(), true)
            .expect("valid literal rule compile")
    );
    let before = projector.project(&snapshot);

    settings.rules[0].match_mode = TerminalKeywordHighlightMatchMode::Regex;
    settings.rules[0].pattern = "(".to_owned();
    let first_error = projector.update(settings.clone(), true).unwrap_err();
    let after_failure = projector.project(&snapshot);
    let second_error = projector.update(settings, true).unwrap_err();

    assert_eq!(first_error, "终端关键词规则无效");
    assert_eq!(second_error, first_error);
    assert!(Arc::ptr_eq(&before, &after_failure));
    assert!(Arc::ptr_eq(&after_failure, &projector.project(&snapshot)));
}

/// After matching across soft line breaks and style settings, two semi-open cell regions are returned for each of the two lines.
#[test]
fn match_spans_soft_wrapped_rows() {
    let first = test_row(
        20,
        true,
        "ER",
        vec![
            TerminalTextCellSpan {
                byte_range: 0..1,
                column_range: 0..1,
            },
            TerminalTextCellSpan {
                byte_range: 1..2,
                column_range: 1..2,
            },
        ],
    );
    let second = test_row(
        21,
        false,
        "ROR界",
        vec![
            TerminalTextCellSpan {
                byte_range: 0..1,
                column_range: 0..1,
            },
            TerminalTextCellSpan {
                byte_range: 1..2,
                column_range: 1..2,
            },
            TerminalTextCellSpan {
                byte_range: 2..3,
                column_range: 2..3,
            },
            TerminalTextCellSpan {
                byte_range: 3..6,
                column_range: 3..5,
            },
        ],
    );
    let snapshot = test_snapshot(vec![first, second]);
    let mut settings = TerminalKeywordHighlightSettings::default();
    settings
        .rules
        .push(rule("ERROR界", TerminalKeywordHighlightMatchMode::Literal));
    let mut projector = KeywordOverlayProjector::default();

    projector
        .update(settings, true)
        .expect("literal rule compiles");
    let matches = projector.project(&snapshot);

    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0].range.start.line, 20);
    assert_eq!(matches[0].range.start.column, 0);
    assert_eq!(matches[0].range.end.column, 2);
    assert_eq!(matches[1].range.start.line, 21);
    assert_eq!(matches[1].range.start.column, 0);
    assert_eq!(matches[1].range.end.column, 5);
}

/// The boundaries between Unicode letters and numbers must be respected, ensuring that only individual keywords are displayed in separate cells.
#[test]
fn whole_word_respects_unicode_letters_and_numbers() {
    let text = "x警告 警告2 警告";
    let spans = vec![
        TerminalTextCellSpan {
            byte_range: 0..1,
            column_range: 0..1,
        },
        TerminalTextCellSpan {
            byte_range: 1..4,
            column_range: 1..3,
        },
        TerminalTextCellSpan {
            byte_range: 4..7,
            column_range: 3..5,
        },
        TerminalTextCellSpan {
            byte_range: 7..8,
            column_range: 5..6,
        },
        TerminalTextCellSpan {
            byte_range: 8..11,
            column_range: 6..8,
        },
        TerminalTextCellSpan {
            byte_range: 11..14,
            column_range: 8..10,
        },
        TerminalTextCellSpan {
            byte_range: 14..15,
            column_range: 10..11,
        },
        TerminalTextCellSpan {
            byte_range: 15..16,
            column_range: 11..12,
        },
        TerminalTextCellSpan {
            byte_range: 16..19,
            column_range: 12..14,
        },
        TerminalTextCellSpan {
            byte_range: 19..22,
            column_range: 14..16,
        },
    ];
    let snapshot = test_snapshot(vec![test_row(30, false, text, spans)]);
    let mut settings = TerminalKeywordHighlightSettings::default();
    settings
        .rules
        .push(rule("警告", TerminalKeywordHighlightMatchMode::WholeWord));
    let mut projector = KeywordOverlayProjector::default();

    projector
        .update(settings, true)
        .expect("whole-word rule compiles");
    let matches = projector.project(&snapshot);

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].range.start.column, 12);
    assert_eq!(matches[0].range.end.column, 16);
}

/// The first keyword in the ordered rules list will take up a certain number of bytes. Subsequent overlapping keywords will not cover up the color of the first keyword.
#[test]
fn first_rule_wins_overlapping_matches() {
    let row = test_row(
        40,
        false,
        "ERROR",
        vec![TerminalTextCellSpan {
            byte_range: 0..5,
            column_range: 0..5,
        }],
    );
    let snapshot = test_snapshot(vec![row]);
    let mut settings = TerminalKeywordHighlightSettings::default();
    let mut first = rule("ERROR", TerminalKeywordHighlightMatchMode::Literal);
    first.style = TerminalKeywordHighlightStyle::Red;
    let mut overlapping = rule("RR", TerminalKeywordHighlightMatchMode::Literal);
    overlapping.style = TerminalKeywordHighlightStyle::Blue;
    settings.rules.extend([first, overlapping]);
    let mut projector = KeywordOverlayProjector::default();

    projector
        .update(settings, true)
        .expect("literal rules compile");
    let matches = projector.project(&snapshot);

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].range.start.column, 0);
    assert_eq!(matches[0].range.end.column, 5);
    assert_eq!(
        matches[0].style.foreground,
        Some(kerminal_terminal::snapshot::TerminalRgb::new(
            0xfc, 0xa5, 0xa5
        ))
    );
}

/// The boundaries of the style “run” must not interrupt the search for a particular word, nor should they extend to cells that have not been hit during the search.
#[test]
fn match_spans_adjacent_style_runs() {
    let row = test_row_with_runs(
        50,
        false,
        vec![
            test_run(
                0,
                2,
                "ER",
                vec![TerminalTextCellSpan {
                    byte_range: 0..2,
                    column_range: 0..2,
                }],
            ),
            test_run(
                2,
                5,
                "ROR",
                vec![TerminalTextCellSpan {
                    byte_range: 0..3,
                    column_range: 2..5,
                }],
            ),
        ],
    );
    let snapshot = test_snapshot(vec![row]);
    let mut settings = TerminalKeywordHighlightSettings::default();
    settings
        .rules
        .push(rule("ERROR", TerminalKeywordHighlightMatchMode::Literal));
    let mut projector = KeywordOverlayProjector::default();

    projector
        .update(settings, true)
        .expect("literal rule compiles");
    let matches = projector.project(&snapshot);

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].range.start.column, 0);
    assert_eq!(matches[0].range.end.column, 5);
}

/// The same revision is reused to generate the Arc result. After the output revision changes, the projection is re performed to remove any outdated hits.
#[test]
fn cached_projection_is_invalidated_by_snapshot_revision() {
    let row = test_row(
        60,
        false,
        "ERROR",
        vec![TerminalTextCellSpan {
            byte_range: 0..5,
            column_range: 0..5,
        }],
    );
    let snapshot = test_snapshot(vec![row]);
    let mut settings = TerminalKeywordHighlightSettings::default();
    settings
        .rules
        .push(rule("ERROR", TerminalKeywordHighlightMatchMode::Literal));
    let mut projector = KeywordOverlayProjector::default();
    projector
        .update(settings, true)
        .expect("literal rule compiles");

    let first = projector.project(&snapshot);
    let cached = projector.project(&snapshot);
    let mut next_snapshot = snapshot.clone();
    next_snapshot.revision += 1;
    next_snapshot.rows = Arc::from([test_row(
        60,
        false,
        "clean",
        (0..5)
            .map(|column| TerminalTextCellSpan {
                byte_range: column..column + 1,
                column_range: column as u16..column as u16 + 1,
            })
            .collect(),
    )]);
    let updated = projector.project(&next_snapshot);

    assert!(Arc::ptr_eq(&first, &cached));
    assert_eq!(first.len(), 1);
    assert!(updated.is_empty());
}

/// During the standby screen mode, no keyword overrides will be applied. The functionality will resume once you return to the main screen. Searches/selected items that fall outside the projection range will not be processed.
///
/// @author kongweiguang
#[test]
fn alternate_screen_suppresses_keyword_projection_and_restores_on_primary() {
    let row = test_row(
        70,
        false,
        "ERROR",
        vec![TerminalTextCellSpan {
            byte_range: 0..5,
            column_range: 0..5,
        }],
    );
    let primary = test_snapshot(vec![row.clone()]);
    let mut settings = TerminalKeywordHighlightSettings::default();
    settings
        .rules
        .push(rule("ERROR", TerminalKeywordHighlightMatchMode::Literal));
    let mut projector = KeywordOverlayProjector::default();
    projector
        .update(settings, true)
        .expect("literal rule compiles");

    assert_eq!(projector.project(&primary).len(), 1);

    let mut alternate = primary.clone();
    alternate.revision += 1;
    alternate.grid_epoch += 1;
    alternate.modes.screen_epoch += 1;
    alternate.modes.alternate_screen = true;
    let suppressed = projector.project(&alternate);
    assert!(suppressed.is_empty());

    let mut restored = primary.clone();
    restored.revision += 2;
    restored.grid_epoch += 2;
    restored.modes.screen_epoch += 2;
    let matches = projector.project(&restored);
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].range.start.line, 70);
}

/// Even if the revision number remains the same, any changes to grid_epoch or screen_epoch must cause the old projection cache to become invalid.
///
/// @author kongweiguang
#[test]
fn projection_cache_is_isolated_by_grid_and_screen_epoch() {
    let matching_row = test_row(
        80,
        false,
        "ERROR",
        vec![TerminalTextCellSpan {
            byte_range: 0..5,
            column_range: 0..5,
        }],
    );
    let clean_row = test_row(
        80,
        false,
        "clean",
        vec![TerminalTextCellSpan {
            byte_range: 0..5,
            column_range: 0..5,
        }],
    );
    let base = test_snapshot(vec![matching_row.clone()]);
    let mut settings = TerminalKeywordHighlightSettings::default();
    settings
        .rules
        .push(rule("ERROR", TerminalKeywordHighlightMatchMode::Literal));
    let mut projector = KeywordOverlayProjector::default();
    projector
        .update(settings, true)
        .expect("literal rule compiles");
    let base_projection = projector.project(&base);
    assert_eq!(base_projection.len(), 1);

    // When the backup screen returns before a clean projection is available, it must not overwrite the results stored in the main screen.
    let mut alternate = base.clone();
    alternate.modes.alternate_screen = true;
    alternate.modes.screen_epoch += 1;
    alternate.grid_epoch += 1;
    assert!(projector.project(&alternate).is_empty());
    assert!(Arc::ptr_eq(&base_projection, &projector.project(&base)));

    // When there are only changes in grid_epoch between revisions, the old hit information cannot be reused. It is necessary to project the current row again.
    let mut grid_changed = base.clone();
    grid_changed.grid_epoch += 1;
    grid_changed.rows = Arc::from([clean_row.clone()]);
    assert!(projector.project(&grid_changed).is_empty());

    // Even when there are only changes in screen_epoch, it still cannot hit the cache on the other screen.
    let mut screen_base = base.clone();
    screen_base.grid_epoch += 2;
    assert_eq!(projector.project(&screen_base).len(), 1);
    let mut screen_changed = screen_base.clone();
    screen_changed.modes.screen_epoch += 1;
    screen_changed.rows = Arc::from([clean_row]);
    assert!(projector.project(&screen_changed).is_empty());
}

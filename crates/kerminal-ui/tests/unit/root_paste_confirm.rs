//! Multi-line paste operation, as well as merging of multiple items, are subject to certain constraints related to cross-platform line breaking and Unicode handling.
//!
//! @author kongweiguang

use super::{PREVIEW_LINE_CHARS, input_target_matches, preview, single_line};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};

/// The total number of lines for combinations of Windows, Unix, and isolated CR characters should be counted accurately. Be sure not to overlook any empty lines at the end of the text.
///
/// @author kongweiguang
#[test]
fn preview_counts_all_newline_forms_and_preserves_trailing_empty_line() {
    let (count, shown) = preview("一\r\n二\r三\n四\n");
    assert_eq!(count, 5);
    assert_eq!(shown, "一\n二\n三\n四");
}

/// Long Unicode lines are truncated at character boundaries. In the preview, UTF-8 bytes are not split apart, and it is indicated that there may be additional content that hasn’t been displayed yet.
///
/// @author kongweiguang
#[test]
fn preview_truncates_long_unicode_lines_on_character_boundaries() {
    let text = "字".repeat(PREVIEW_LINE_CHARS + 1);
    let (count, shown) = preview(&text);
    assert_eq!(count, 1);
    assert_eq!(shown, format!("{}…", "字".repeat(PREVIEW_LINE_CHARS)));
}

/// For reconnects with the same SessionId, switching panes, or replacing input entities, it is necessary to revoke the original confirmation to prevent premature pasting.
///
/// @author kongweiguang
#[test]
fn confirmation_rejects_stale_binding_and_input_entity() {
    let original = UiSessionBinding {
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        session_generation: 1,
    };
    let mut reconnected = original.clone();
    reconnected.session_generation += 1;
    let mut moved = original.clone();
    moved.owner = SessionOwner::Ui {
        tab_id: TabId::new(),
        pane_id: PaneId::new(),
    };
    assert!(input_target_matches(
        &original,
        Some(&original),
        Some(&original),
        true
    ));
    assert!(!input_target_matches(
        &original,
        Some(&reconnected),
        Some(&reconnected),
        true
    ));
    assert!(!input_target_matches(
        &original,
        Some(&moved),
        Some(&original),
        true
    ));
    assert!(!input_target_matches(
        &original,
        Some(&original),
        Some(&original),
        false
    ));
    assert!(!input_target_matches(
        &original,
        None,
        Some(&original),
        true
    ));
}

/// CRLF is merged only once. All remaining blanks and trailing newlines are retained, to prevent any unintentional changes to adjacent parameters.
///
/// @author kongweiguang
#[test]
fn single_line_preserves_non_newline_text() {
    assert_eq!(single_line("a\r\nb\rc\nd\n"), "a b c d ");
}

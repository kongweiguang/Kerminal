//! Find the panel mode transition regression.
//!
//! @author kongweiguang

use super::SearchPanelMode;

/// Use Ctrl/Cmd+F to switch from the “Close” or “Replace” mode to the compact search mode. This will remove any replaced lines from the text.
#[test]
fn find_shortcut_keeps_replace_collapsed() {
    assert_eq!(SearchPanelMode::Closed.show_find(), SearchPanelMode::Find);
    assert_eq!(SearchPanelMode::Replace.show_find(), SearchPanelMode::Find);
    assert!(SearchPanelMode::Find.is_visible());
    assert!(!SearchPanelMode::Find.shows_replace());
}

/// Press Ctrl/Cmd+H to enter the replacement mode, regardless of the current panel state. This function does not depend on the location of the removed toolbars.
#[test]
fn replace_shortcut_opens_replace_from_any_search_mode() {
    assert_eq!(
        SearchPanelMode::Closed.show_replace(),
        SearchPanelMode::Replace
    );
    assert_eq!(
        SearchPanelMode::Find.show_replace(),
        SearchPanelMode::Replace
    );
    assert!(SearchPanelMode::Replace.shows_replace());
}

/// In the closed state, there are no visible input lines. This space is shared by the “Escape” button and the explicit closure button, allowing them to operate under the same business context.
#[test]
fn close_hides_both_find_and_replace() {
    let closed = SearchPanelMode::Replace.close();
    assert_eq!(closed, SearchPanelMode::Closed);
    assert!(!closed.is_visible());
    assert!(!closed.shows_replace());
}

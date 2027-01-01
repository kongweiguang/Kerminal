//! The right-click menu in the Root terminal does not reassign the old pane/generation to the current focus for regression testing.
//!
//! @author kongweiguang

use kerminal_core::model::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use kerminal_core::sessions::UiSessionBinding;

use crate::features::workspace_panes::WorkspacePaneEvent;
use crate::root::terminal_context_menu::{
    ContextMenuAnchorMode, TerminalContextMenuAction, binding_matches_exactly,
    clear_screen_input_event, resolve_context_menu_anchor_mode,
    split_menu_action_requires_terminal_focus, terminal_context_menu_requires_target_anchor,
    terminal_right_click_requires_focus, terminal_split_menu_actions,
    workspace_pane_event_for_menu_action,
};
use crate::terminal_interaction::TerminalRightClickAction;
use kerminal_core::model::workspace::SplitDirection;
use kerminal_terminal::{input::encode_input, snapshot::TerminalModes};

/// Created a stable UI owner sample; random opaque IDs are used to avoid any dependencies on production naming conventions during testing.
///
/// @author kongweiguang
fn binding() -> UiSessionBinding {
    UiSessionBinding {
        session_id: SessionId::new(),
        owner: SessionOwner::Ui {
            tab_id: TabId::new(),
            pane_id: PaneId::new(),
        },
        session_generation: 7,
    }
}

/// After reconnecting to the same session, the state has changed. The old context menu actions must be rejected.
///
/// @author kongweiguang
#[test]
fn context_menu_rejects_a_binding_from_an_earlier_session_generation() {
    let expected = binding();
    let mut reconnected = expected.clone();
    reconnected.session_generation += 1;

    assert!(!binding_matches_exactly(&expected, &reconnected));
    assert!(binding_matches_exactly(&expected, &expected));
}

/// When the pane identity changes, even if the session text remains the same, the old menu operations cannot be transferred to the new pane.
///
/// @author kongweiguang
#[test]
fn context_menu_rejects_a_different_owner_for_the_same_session() {
    let expected = binding();
    let mut moved = expected.clone();
    moved.owner = SessionOwner::Ui {
        tab_id: TabId::new(),
        pane_id: PaneId::new(),
    };

    assert!(!binding_matches_exactly(&expected, &moved));
}

/// The screen clearing menu retains the old-style operation of pressing Ctrl+L to trigger the semantic clearing function. No local scrollbacks or visual artifacts are deleted during this process.
///
/// @author kongweiguang
#[test]
fn clear_screen_menu_encodes_ctrl_l_for_the_captured_terminal() {
    assert_eq!(
        encode_input(&clear_screen_input_event(), TerminalModes::default()),
        Some(vec![0x0c])
    );
}

/// For the regular Menu option, right-clicking doesn’t explicitly change the focus of the input element. Only when using Paste or FocusOnly does the focus actually change as intended.
///
/// @author kongweiguang
#[test]
fn menu_right_click_does_not_request_focus() {
    assert!(!terminal_right_click_requires_focus(
        TerminalRightClickAction::Menu
    ));
    assert!(terminal_right_click_requires_focus(
        TerminalRightClickAction::Paste
    ));
    assert!(terminal_right_click_requires_focus(
        TerminalRightClickAction::FocusOnly
    ));
}

/// The four-way split pane actions in the right-click menu retain the original pane and insertion position, and no additional options for selecting hosts are provided.
///
/// @author kongweiguang
#[test]
fn split_menu_actions_keep_direction_and_source_pane() {
    let pane_id = PaneId::new();
    let actions = terminal_split_menu_actions();
    assert_eq!(actions.len(), 4);

    for (action, _, _) in actions {
        let event = workspace_pane_event_for_menu_action(action, pane_id.clone());
        match (action, event) {
            (
                TerminalContextMenuAction::Split { direction, before },
                Some(WorkspacePaneEvent::Split {
                    pane_id: event_pane,
                    direction: event_direction,
                    before: event_before,
                }),
            ) => {
                assert_eq!(event_pane, pane_id);
                assert_eq!(event_direction, direction);
                assert_eq!(event_before, before);
            }
            _ => panic!("每个分屏菜单项都应映射到匹配的布局事件"),
        }
    }
    assert!(
        workspace_pane_event_for_menu_action(TerminalContextMenuAction::Paste, pane_id).is_none()
    );
}

/// Split pane actions trigger asynchronous focus takeover; other menu actions continue to follow their existing focus policies.
///
/// @author kongweiguang
#[test]
fn only_split_menu_actions_anchor_terminal_focus_before_handoff() {
    assert!(split_menu_action_requires_terminal_focus(
        TerminalContextMenuAction::Split {
            direction: SplitDirection::Horizontal,
            before: false,
        }
    ));
    for action in [
        TerminalContextMenuAction::CopySelection,
        TerminalContextMenuAction::ClearSelection,
        TerminalContextMenuAction::SelectAll,
        TerminalContextMenuAction::Paste,
        TerminalContextMenuAction::Search,
        TerminalContextMenuAction::ClearScrollback,
        TerminalContextMenuAction::ClearScreen,
    ] {
        assert!(!split_menu_action_requires_terminal_focus(action));
    }
}

/// Clearing historical actions must be performed after returning to the original binding, to prevent right-click actions on unfocused split panes from affecting other terminals.
///
/// @author kongweiguang
#[test]
fn context_menu_target_anchor_covers_command_output_selection_and_scrollback_actions() {
    assert!(terminal_context_menu_requires_target_anchor(
        TerminalContextMenuAction::ClearScrollback
    ));
    for action in [
        TerminalContextMenuAction::CopySelection,
        TerminalContextMenuAction::ClearSelection,
        TerminalContextMenuAction::SelectAll,
        TerminalContextMenuAction::Paste,
        TerminalContextMenuAction::Search,
        TerminalContextMenuAction::ClearScreen,
        TerminalContextMenuAction::Split {
            direction: SplitDirection::Horizontal,
            before: false,
        },
    ] {
        assert!(!terminal_context_menu_requires_target_anchor(action));
    }
}

/// The modal block must occur before the right-click action is rejected due to focus change. When
/// the terminal transitions from running state to read-only history during menu opening, it will
/// smoothly return to the historical anchor point as long as the view binding with the same
/// `UiSessionBinding` remains valid.
///
/// @author kongweiguang
#[test]
fn context_menu_anchor_mode_respects_modals_and_live_to_history_transition() {
    assert_eq!(
        resolve_context_menu_anchor_mode(true, true, true),
        ContextMenuAnchorMode::Unavailable
    );
    assert_eq!(
        resolve_context_menu_anchor_mode(true, false, true),
        ContextMenuAnchorMode::Unavailable
    );
    assert_eq!(
        resolve_context_menu_anchor_mode(false, true, true),
        ContextMenuAnchorMode::LiveCanvas
    );
    assert_eq!(
        resolve_context_menu_anchor_mode(false, false, true),
        ContextMenuAnchorMode::ReadOnlyHistory
    );
    assert_eq!(
        resolve_context_menu_anchor_mode(false, false, false),
        ContextMenuAnchorMode::Unavailable
    );
}

//! Root 终端右键菜单不会将旧 pane/generation 绑定改投当前焦点的回归测试。
//!
//! @author kongweiguang

use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};

use crate::features::workspace_panes::WorkspacePaneEvent;
use crate::root::terminal_context_menu::{
    ContextMenuAnchorMode, TerminalContextMenuAction, binding_matches_exactly,
    clear_screen_input_event, resolve_context_menu_anchor_mode,
    split_menu_action_requires_terminal_focus, terminal_context_menu_requires_target_anchor,
    terminal_right_click_requires_focus, terminal_split_menu_actions,
    workspace_pane_event_for_menu_action,
};
use crate::terminal_interaction::TerminalRightClickAction;
use kerminal_domain::workspace::SplitDirection;
use kerminal_terminal::{input::encode_input, snapshot::TerminalModes};

/// 创建稳定 UI owner 样本；随机 opaque IDs 避免测试依赖生产命名约定。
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

/// 同会话重连后 generation 已变化，旧 context menu action 必须被拒绝。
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

/// pane identity 改变时即使 session 文本相同也不能把旧菜单操作送到新 pane。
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

/// 清屏菜单保持旧版 Ctrl+L 输入语义，不删除本地 scrollback 或伪报视觉清屏。
///
/// @author kongweiguang
#[test]
fn clear_screen_menu_encodes_ctrl_l_for_the_captured_terminal() {
    assert_eq!(
        encode_input(&clear_screen_input_event(), TerminalModes::default()),
        Some(vec![0x0c])
    );
}

/// 普通 Menu 右键不请求切换输入焦点；Paste 与 FocusOnly 才按设置显式改变焦点。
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

/// 右键菜单的四向分屏动作都保留原 pane 和插入位置，且不再提供选主机入口。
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

/// 分屏动作触发异步焦点接管；其它菜单动作仍按各自已有的焦点策略执行。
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
        TerminalContextMenuAction::CopyLastCommandOutput,
        TerminalContextMenuAction::QuickSelect,
        TerminalContextMenuAction::ToggleCopyMode,
        TerminalContextMenuAction::Paste,
        TerminalContextMenuAction::Search,
        TerminalContextMenuAction::ClearScrollback,
        TerminalContextMenuAction::ClearScreen,
    ] {
        assert!(!split_menu_action_requires_terminal_focus(action));
    }
}

/// 新增的命令输出复制、快速选择、Vi 复制模式与清空历史动作都必须锚定回原 binding 后执行，
/// 避免未聚焦分屏上的右键动作落到其它终端。
///
/// @author kongweiguang
#[test]
fn context_menu_target_anchor_covers_command_output_selection_and_scrollback_actions() {
    for action in [
        TerminalContextMenuAction::CopyLastCommandOutput,
        TerminalContextMenuAction::QuickSelect,
        TerminalContextMenuAction::ToggleCopyMode,
        TerminalContextMenuAction::ClearScrollback,
    ] {
        assert!(terminal_context_menu_requires_target_anchor(action));
    }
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

/// 模态阻断必须先于焦点变更拒绝右键动作；菜单打开期间终端由运行态退入只读历史时，
/// 只要同一 `UiSessionBinding` 的视图绑定仍有效就平滑回退到历史锚点。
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

//! IME candidate geometry and cancellation regressions for pane input handlers.
//!
//! @author kongweiguang

use super::*;
use kerminal_application::preferences::TerminalSettings;
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use kerminal_terminal::snapshot::TerminalCursorShape;

/// 使用生产默认度量构造投影，确保回归测试验证候选定位共用的视口门禁。
///
/// @author kongweiguang
fn ime_projection(scrollback_offset: usize) -> PaneImeProjection {
    PaneImeProjection {
        cursor: TerminalCursor {
            row: 2,
            column: 5,
            shape: TerminalCursorShape::Block,
            style_from_terminal: false,
            blink_from_terminal: false,
            blinking: false,
            visible: true,
        },
        scrollback_offset,
        columns: 40,
        metrics: TerminalMetrics::from_settings(&TerminalSettings::default(), &[]),
    }
}

/// 历史快照仍有 viewport 光标坐标，但不能为 IME 候选框提供锚点。
///
/// @author kongweiguang
#[test]
fn historical_ime_projection_cannot_supply_candidate_anchor() {
    let historical = ime_projection(7);
    let live = ime_projection(0);

    assert!(!historical.allows_candidate_position());
    assert!(live.allows_candidate_position());
}

/// Anchor change detection must cover cursor row, column, scrollback offset, and column width
/// so coordinate refreshes trigger only when geometry relevant to IME placement actually changes.
///
/// @author kongweiguang
#[test]
fn ime_projection_detects_anchor_changes() {
    let base = ime_projection(0);
    assert!(!base.anchor_differs(base.cursor, 0, 40));

    let mut moved_row = base.cursor;
    moved_row.row = 3;
    assert!(base.anchor_differs(moved_row, 0, 40));

    let mut moved_col = base.cursor;
    moved_col.column = 6;
    assert!(base.anchor_differs(moved_col, 0, 40));

    assert!(base.anchor_differs(base.cursor, 1, 40));
    assert!(base.anchor_differs(base.cursor, 0, 39));
}

/// Preedit horizontal clamping keeps text at the cursor when it fits, shifts left near the right
/// edge of narrow panes, and pins oversized composition text to the row's left boundary.
///
/// @author kongweiguang
#[test]
fn clamp_ime_preedit_origin_keeps_text_inside_visible_row() {
    use crate::terminal_metrics::clamp_ime_preedit_origin_x;

    assert_eq!(
        clamp_ime_preedit_origin_x(px(40.0), px(50.0), px(12.0), px(212.0)),
        px(40.0)
    );
    assert_eq!(
        clamp_ime_preedit_origin_x(px(200.0), px(50.0), px(12.0), px(212.0)),
        px(162.0)
    );
    assert_eq!(
        clamp_ime_preedit_origin_x(px(180.0), px(300.0), px(12.0), px(212.0)),
        px(12.0)
    );
    assert_eq!(
        clamp_ime_preedit_origin_x(px(0.0), px(20.0), px(12.0), px(212.0)),
        px(12.0)
    );
}

/// 取消会清空本地 marked text；unmark 回调自身不得把预编辑内容变成终端提交。
///
/// @author kongweiguang
#[test]
fn cancelling_marked_text_clears_preedit_without_commit_state() {
    let binding = UiSessionBinding {
        session_id: SessionId::parse("session-ime").expect("测试 session id 有效"),
        owner: SessionOwner::Ui {
            tab_id: TabId::parse("tab-ime").expect("测试 tab id 有效"),
            pane_id: PaneId::parse("pane-ime").expect("测试 pane id 有效"),
        },
        session_generation: 3,
    };
    let mut state = PaneInputState::new(binding);

    let _ = state.update_composition("取消的预编辑", None);
    assert!(state.composition.is_some());
    assert_eq!(state.buffer, "取消的预编辑");

    state.cancel_composition();
    assert!(state.composition.is_none());
    assert!(state.buffer.is_empty());
    assert!(state.can_send_kitty_associated_text());
}

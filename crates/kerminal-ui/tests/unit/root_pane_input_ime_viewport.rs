//! IME candidate geometry and cancellation regressions for pane input handlers.
//!
//! @author kongweiguang

use super::*;
use kerminal_core::model::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use kerminal_core::preferences::TerminalSettings;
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

/// `SyncedImeAnchor` tracks cursor coordinates, scrollback offset, column count, and canvas
/// bounds so idle cursor/focus/resize changes refresh Linux XIM/Wayland and Windows anchors.
///
/// @author kongweiguang
#[test]
fn synced_ime_anchor_tracks_focus_cursor_bounds_and_scrollback_for_idle_sync() {
    let base = ime_projection(0);
    let canvas = bounds(point(px(10.0), px(20.0)), size(px(320.0), px(200.0)));
    let anchor = SyncedImeAnchor::from_projection(&base, canvas);
    assert_eq!(anchor, SyncedImeAnchor::from_projection(&base, canvas));

    let mut moved_row = base.clone();
    moved_row.cursor.row = 3;
    assert_ne!(anchor, SyncedImeAnchor::from_projection(&moved_row, canvas));

    let mut moved_col = base.clone();
    moved_col.cursor.column = 6;
    assert_ne!(anchor, SyncedImeAnchor::from_projection(&moved_col, canvas));

    let mut scrolled = base.clone();
    scrolled.scrollback_offset = 1;
    assert_ne!(anchor, SyncedImeAnchor::from_projection(&scrolled, canvas));

    let mut narrower = base.clone();
    narrower.columns = 39;
    assert_ne!(anchor, SyncedImeAnchor::from_projection(&narrower, canvas));

    let moved_canvas = bounds(point(px(14.0), px(20.0)), size(px(320.0), px(200.0)));
    assert_ne!(
        anchor,
        SyncedImeAnchor::from_projection(&base, moved_canvas)
    );

    let resized_canvas = bounds(point(px(10.0), px(20.0)), size(px(280.0), px(200.0)));
    assert_ne!(
        anchor,
        SyncedImeAnchor::from_projection(&base, resized_canvas)
    );
}

/// Shared IME preedit horizontal layout keeps text at the cursor when it fits, shifts left near
/// the right edge, and scrolls oversized preedit text to keep the active caret inside the row.
///
/// @author kongweiguang
#[test]
fn layout_ime_preedit_keeps_caret_visible_across_fit_edge_and_narrow_overflow() {
    use crate::terminal_metrics::layout_ime_preedit_x;

    // Fits comfortably at the cursor.
    assert_eq!(
        layout_ime_preedit_x(px(40.0), px(50.0), px(30.0), px(2.0), px(12.0), px(212.0)),
        (px(40.0), px(70.0))
    );
    // Fits in the row but would overflow right edge; shifts left while preserving caret offset.
    assert_eq!(
        layout_ime_preedit_x(px(200.0), px(50.0), px(50.0), px(2.0), px(12.0), px(212.0)),
        (px(162.0), px(210.0))
    );
    // Wider than a narrow sidebar with caret at the end: scrolls left so the tail stays visible.
    assert_eq!(
        layout_ime_preedit_x(
            px(180.0),
            px(300.0),
            px(300.0),
            px(2.0),
            px(12.0),
            px(212.0)
        ),
        (px(-90.0), px(210.0))
    );
    // Wider than a narrow sidebar with caret at the start: pins start to row_left.
    assert_eq!(
        layout_ime_preedit_x(px(180.0), px(300.0), px(0.0), px(2.0), px(12.0), px(212.0)),
        (px(12.0), px(12.0))
    );
    // Empty preedit clamps cursor inside [row_left, row_right - caret_width].
    assert_eq!(
        layout_ime_preedit_x(px(0.0), px(0.0), px(0.0), px(8.0), px(12.0), px(212.0)),
        (px(12.0), px(12.0))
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

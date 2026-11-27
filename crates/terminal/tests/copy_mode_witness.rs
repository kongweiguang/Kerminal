//! Copy Mode 行证据、原地覆盖和滚动映射回归。
//!
//! @author kongweiguang

use std::sync::Arc;

use kerminal_domain::{identity::SessionId, sessions::TerminalSize};
use kerminal_terminal::{
    CopyModeAction, CopyModeExitReason, CopyModeKey, CopyModeState, TerminalEngine, TerminalLimits,
    snapshot::{RenderSnapshot, RenderSnapshotRequest, TerminalPoint},
};

/// 使用真实 VT 网格，确保覆盖和滚动遵循生产坐标代次。
///
/// @author kongweiguang
fn engine() -> TerminalEngine {
    TerminalEngine::new(
        SessionId::new(),
        TerminalSize::new(16, 4, 0, 0).expect("valid dimensions"),
        TerminalLimits::default(),
    )
    .expect("bounded engine")
}

/// 从真实快照建立跨行选择，让锚点和光标分别承受覆盖测试。
///
/// @author kongweiguang
fn selected(engine: &mut TerminalEngine) -> (CopyModeState, RenderSnapshot) {
    engine.process_output(b"anchor\r\ncursor");
    let view = engine.render_snapshot(RenderSnapshotRequest::default());
    let mut mode = CopyModeState::new(&view);
    mode.handle_key(CopyModeKey::Character('0'), &view);
    mode.handle_key(CopyModeKey::Up, &view);
    mode.handle_key(CopyModeKey::Character('v'), &view);
    mode.handle_key(CopyModeKey::Down, &view);
    assert!(mode.selection().is_some());
    (mode, view)
}

/// 原地覆盖锚点或光标不改变 grid_epoch，仍须中止复制并暴露可提示的原因。
///
/// @author kongweiguang
#[test]
fn overwritten_visible_anchor_or_cursor_rejects_copy() {
    for rewrite in [b"\x1b[1;1HANCHOR".as_slice(), b"\x1b[2;1HCURSOR"] {
        let mut terminal = engine();
        let (mut mode, before) = selected(&mut terminal);
        terminal.process_output(rewrite);
        let after = terminal.render_snapshot(RenderSnapshotRequest::default());
        assert_eq!(after.grid_epoch, before.grid_epoch);
        assert_eq!(
            mode.handle_key(CopyModeKey::Character('y'), &after),
            CopyModeAction::Exit
        );
        assert_eq!(mode.exit_reason(), Some(CopyModeExitReason::ContentChanged));
        assert_eq!(mode.selection(), None);
    }
}

/// resume 即使没有待续词运动也必须校验可见锚点，不能让迟到滚动结果保留旧选区。
///
/// @author kongweiguang
#[test]
fn resume_rejects_rewritten_anchor() {
    let mut terminal = engine();
    let (mut mode, before) = selected(&mut terminal);
    terminal.process_output(b"\x1b[1;1HANCHOR");
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(after.grid_epoch, before.grid_epoch);
    assert_eq!(mode.resume(&after), CopyModeAction::Exit);
    assert_eq!(mode.exit_reason(), Some(CopyModeExitReason::ContentChanged));
    assert_eq!(mode.selection(), None);
}

/// 即使文字不变，终端列宽或软换行证据变化也必须拒绝旧端点。
///
/// @author kongweiguang
#[test]
fn changed_width_or_wrap_invalidates_witness() {
    for change_width in [false, true] {
        let mut terminal = engine();
        let (mut mode, mut view) = selected(&mut terminal);
        let rows = Arc::make_mut(&mut view.rows);
        let row = rows
            .iter_mut()
            .find(|row| row.absolute_line == 0)
            .expect("anchor visible");
        if change_width {
            let runs = Arc::make_mut(&mut row.runs);
            let spans = Arc::make_mut(&mut runs[0].cell_spans);
            spans[0].column_range.end += 1;
        } else {
            row.wrapped = !row.wrapped;
        }
        assert_eq!(
            mode.handle_key(CopyModeKey::Enter, &view),
            CopyModeAction::Exit
        );
        assert_eq!(mode.exit_reason(), Some(CopyModeExitReason::ContentChanged));
    }
}

/// 待续词运动的目标也保存行证据，不能在滚动回执前静默接受被替换的候选文字。
///
/// @author kongweiguang
#[test]
fn pending_word_candidate_is_checked_before_resume() {
    let mut terminal = TerminalEngine::new(
        SessionId::new(),
        TerminalSize::new(10, 2, 0, 0).expect("valid dimensions"),
        TerminalLimits::default(),
    )
    .expect("bounded engine");
    terminal.process_output(b"one\r\ntwo\r\nthree\r\nfour");
    terminal.scroll_to_offset(1);
    let mut view = terminal.render_snapshot(RenderSnapshotRequest::default());
    let mut mode = CopyModeState::new(&view);
    mode.handle_key(CopyModeKey::Character('0'), &view);
    assert_eq!(
        mode.handle_key(CopyModeKey::Character('b'), &view),
        CopyModeAction::ScrollTo(2)
    );
    let rows = Arc::make_mut(&mut view.rows);
    let row = rows
        .iter_mut()
        .find(|row| row.absolute_line == -1)
        .expect("candidate visible");
    let runs = Arc::make_mut(&mut row.runs);
    let original = runs[0].text.to_string();
    assert!(original.contains("two"));
    runs[0].text = Arc::from(original.replacen("two", "TWO", 1));
    assert_eq!(mode.resume(&view), CopyModeAction::Exit);
    assert_eq!(mode.exit_reason(), Some(CopyModeExitReason::ContentChanged));
}

/// 全屏上滚后按 origin 平移两个端点，只有真实内容一致才可继续选择和复制。
///
/// @author kongweiguang
#[test]
fn matching_witnesses_survive_proven_scroll() {
    let mut terminal = engine();
    let (mut mode, before) = selected(&mut terminal);
    terminal.process_output(b"\x1b[4;1H\r\n");
    terminal.scroll_to_offset(1);
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(after.grid_epoch, before.grid_epoch);
    assert!(after.scroll_origin > before.scroll_origin);
    assert!(matches!(
        mode.handle_key(CopyModeKey::Right, &after),
        CopyModeAction::UpdateSelection(Some(_))
    ));
    let selection = mode.selection().expect("selection survives proven scroll");
    assert_eq!(
        selection.start,
        TerminalPoint {
            line: -1,
            column: 0
        }
    );
    assert_eq!(selection.end, TerminalPoint { line: 0, column: 1 });
    assert!(matches!(
        mode.handle_key(CopyModeKey::Enter, &after),
        CopyModeAction::CopyAndExit(_)
    ));
}

/// 颜色变化不属于行坐标证据，不应把仍相同的终端文本误报为覆盖。
///
/// @author kongweiguang
#[test]
fn style_only_changes_preserve_witness() {
    let mut terminal = engine();
    let (mut mode, before) = selected(&mut terminal);
    terminal.process_output(b"\x1b[1;1H\x1b[31manchor\x1b[0m");
    let after = terminal.render_snapshot(RenderSnapshotRequest::default());
    assert_eq!(after.grid_epoch, before.grid_epoch);
    assert!(matches!(
        mode.handle_key(CopyModeKey::Right, &after),
        CopyModeAction::UpdateSelection(Some(_))
    ));
}

/// 没有可见行证据的离屏目标不得直接复制；会话切换也不能沿用原有证据。
///
/// @author kongweiguang
#[test]
fn unverified_position_and_other_sessions_fail_closed() {
    let mut terminal = engine();
    terminal.process_output(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
    let view = terminal.render_snapshot(RenderSnapshotRequest::default());
    let mut mode = CopyModeState::new(&view);
    assert!(matches!(
        mode.handle_key(CopyModeKey::Character('g'), &view),
        CopyModeAction::ScrollTo(_)
    ));
    assert_eq!(
        mode.handle_key(CopyModeKey::Character('y'), &view),
        CopyModeAction::Exit
    );
    assert_eq!(
        mode.exit_reason(),
        Some(CopyModeExitReason::UnverifiedPosition)
    );

    let mut other = engine();
    let other_view = other.render_snapshot(RenderSnapshotRequest::default());
    let mut mode = CopyModeState::new(&view);
    assert_eq!(
        mode.handle_key(CopyModeKey::Right, &other_view),
        CopyModeAction::Exit
    );
    assert_eq!(mode.exit_reason(), Some(CopyModeExitReason::GridChanged));
}

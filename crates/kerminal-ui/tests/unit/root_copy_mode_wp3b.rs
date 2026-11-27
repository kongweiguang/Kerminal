//! 验证 Vi 模式对大小写和控制字符的映射，防止平台文本与物理按键混淆。
//!
//! @author kongweiguang

use gpui_kit::{KeyDownEvent, Keystroke};
use kerminal_terminal::copy_mode::CopyModeKey;

use super::{copy_key, copy_witness_expired};
use crate::root::{copy_test_frames::frame, terminal_viewport::copy_frame_matches};
use kerminal_domain::identity::SessionId;
use kerminal_terminal::{
    copy_mode::{CopyModeAction, CopyModeExitReason, CopyModeState},
    snapshot::{
        RenderSnapshot, TerminalAttributes, TerminalColor, TerminalRow, TerminalRun, TerminalStyle,
    },
};

/// 两种退出场景都从可验证的可见行开始，以隔离用户按键与内容替换的影响。
fn visible_copy_frame() -> RenderSnapshot {
    let mut captured = frame(SessionId::new(), Default::default());
    captured.rows = vec![TerminalRow {
        viewport_row: 0,
        absolute_line: 0,
        wrapped: false,
        runs: vec![TerminalRun {
            start_column: 0,
            end_column: 6,
            text: "before".into(),
            cell_spans: Default::default(),
            hyperlink: None,
            style: TerminalStyle {
                foreground: TerminalColor::DefaultForeground,
                background: TerminalColor::DefaultBackground,
                underline_color: None,
                attributes: TerminalAttributes::default(),
            },
        }]
        .into(),
    }]
    .into();
    captured
}

/// 原地改写可见行不改变坐标，状态机仍须报告失效，按键和快照路径均应给出退出提示。
#[test]
fn changed_visible_row_exits_copy_mode_with_reason() {
    let captured = visible_copy_frame();
    let mut state = CopyModeState::new(&captured);
    assert!(!copy_witness_expired(&state));
    let mut changed = captured.clone();
    changed.revision += 1;
    let row = &mut std::sync::Arc::make_mut(&mut changed.rows)[0];
    std::sync::Arc::make_mut(&mut row.runs)[0].text = "replacement".into();
    assert_eq!(state.resume(&changed), CopyModeAction::Exit);
    assert!(copy_witness_expired(&state));
    assert!(!copy_frame_matches(&captured, &changed));
}

/// 正常退出不产生见证失效提示，同 revision 的视口滚动则必须取消待提交复制。
#[test]
fn ordinary_escape_and_late_scroll_have_distinct_copy_outcomes() {
    let captured = visible_copy_frame();
    let mut state = CopyModeState::new(&captured);
    assert_eq!(
        state.handle_key(CopyModeKey::Escape, &captured),
        CopyModeAction::Exit
    );
    assert_eq!(state.exit_reason(), Some(CopyModeExitReason::User));
    assert!(!copy_witness_expired(&state));
    let mut moved = captured.clone();
    moved.scrollback_offset += 1;
    assert!(!copy_frame_matches(&captured, &moved));
}

/// Ctrl+V 可能携带控制字符，块选必须根据物理键识别；大写 V 继续表示行选。
///
/// @author kongweiguang
#[test]
fn copy_mode_resolves_control_and_shift_independently() {
    let mut control = KeyDownEvent {
        keystroke: Keystroke::parse("ctrl-v").expect("合法控制键"),
        is_held: false,
        prefer_character_input: false,
    };
    control.keystroke.key_char = Some("\u{16}".into());
    assert_eq!(copy_key(&control), Some(CopyModeKey::Control('v')));

    let shifted = KeyDownEvent {
        keystroke: Keystroke::parse("shift-v").expect("合法大写键"),
        is_held: false,
        prefer_character_input: true,
    };
    assert_eq!(copy_key(&shifted), Some(CopyModeKey::Character('V')));
    let escape = KeyDownEvent {
        keystroke: Keystroke::parse("escape").expect("合法退出键"),
        is_held: false,
        prefer_character_input: false,
    };
    assert_eq!(copy_key(&escape), Some(CopyModeKey::Escape));
}

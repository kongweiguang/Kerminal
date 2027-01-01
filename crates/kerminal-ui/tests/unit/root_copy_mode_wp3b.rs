//! Verifies the mapping between Vi mode characters and uppercase/lowercase letters as well as control characters, to prevent confusion between platform-specific text and actual keyboard keys.
//!
//! @author kongweiguang

use gpui_kit::{KeyDownEvent, Keystroke};
use kerminal_terminal::copy_mode::CopyModeKey;

use super::{KeyboardCopyMode, copy_key, copy_witness_expired};
use crate::root::{copy_test_frames::frame, terminal_viewport::copy_frame_matches};
use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{identity::SessionId, sessions::SessionOwner};
use kerminal_terminal::{
    copy_mode::{CopyModeAction, CopyModeExitReason, CopyModeState},
    snapshot::{
        RenderSnapshot, TerminalAttributes, TerminalColor, TerminalRow, TerminalRun, TerminalStyle,
    },
};

/// Both exit scenarios start with verifiable visible lines, thereby isolating the effects of user button presses on the content displayed.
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

/// The snapshot does not change the coordinates when the visible lines are rewritten in place. The state machine still needs to report the failure. Both the button press and the snapshot path should provide exit prompts.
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

/// Normal exit does not generate a warning about invalidation. For viewports with the same revision, scrolling must be canceled before submitting the copy.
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

/// Ctrl+V may contain control characters. Block selection needs to be identified based on physical keys. If it’s an uppercase “V”, it indicates line selection.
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

/// Use actual button presses to switch the selection and verify the diagonal coordinates. The reconnection of sessions with the same name must also prevent the old labels from being visible.
///
/// @author kongweiguang
#[test]
fn overlay_label_follows_selection_only_for_its_binding() {
    let binding = UiSessionBinding {
        session_id: SessionId::new(),
        owner: SessionOwner::Mcp,
        session_generation: 1,
    };
    let frame = kerminal_terminal::TerminalEngine::new(
        binding.session_id.clone(),
        Default::default(),
        Default::default(),
    )
    .expect("测试终端")
    .render_snapshot(Default::default());
    let mut mode = KeyboardCopyMode {
        binding: binding.clone(),
        state: CopyModeState::new(&frame),
        pending_offset: None,
    };
    assert_eq!(
        mode.overlay_label(&binding),
        Some(crate::locale::text("复制", "COPY"))
    );
    for (key, zh, en) in [
        (CopyModeKey::Character('v'), "字符选区", "CHAR"),
        (CopyModeKey::Character('V'), "行选区", "LINE"),
        (CopyModeKey::Control('v'), "块选区", "BLOCK"),
        (CopyModeKey::Control('v'), "复制", "COPY"),
    ] {
        mode.state.handle_key(key, &frame);
        assert_eq!(
            mode.overlay_label(&binding),
            Some(crate::locale::text(zh, en))
        );
    }
    let reconnected = UiSessionBinding {
        session_generation: 2,
        ..binding
    };
    assert_eq!(mode.overlay_label(&reconnected), None);
}

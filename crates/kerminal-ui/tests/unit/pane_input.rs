//! Test the binding, IME composition, and reconnect failure behaviors in the fixed pane.
//!
//! @author kongweiguang

use super::*;
use kerminal_core::model::{
    identity::{AgentSessionId, PaneId, SessionId, TabId},
    sessions::SessionOwner,
};

/// Construct a complete UI owner and reconnect mechanism for pure state testing.
fn ui_binding(session: &str, tab: &str, pane: &str, generation: u64) -> UiSessionBinding {
    UiSessionBinding {
        session_id: SessionId::parse(session).expect("测试 session id 有效"),
        owner: SessionOwner::Ui {
            tab_id: TabId::parse(tab).expect("测试 tab id 有效"),
            pane_id: PaneId::parse(pane).expect("测试 pane id 有效"),
        },
        session_generation: generation,
    }
}

/// Enter the identity of the agent. Make sure that the shared type will retain both the agent owner and session generation capabilities.
fn agent_binding(session: &str, agent: &str, generation: u64) -> UiSessionBinding {
    UiSessionBinding {
        session_id: SessionId::parse(session).expect("测试 session id 有效"),
        owner: SessionOwner::Agent {
            agent_session_id: AgentSessionId::parse(agent).expect("测试 agent id 有效"),
        },
        session_generation: generation,
    }
}

/// Multiple pre-editions retain the same generation. The commit event includes the original pane and UTF-8 text.
#[test]
fn composition_commit_keeps_binding_and_generation() {
    let target = ui_binding("session-a", "tab-a", "pane-a", 4);
    let mut state = PaneInputState::new(target.clone());

    let generation = state
        .update_composition("A😀中", Some(3..4))
        .expect("有效 handler 应开始组合");
    assert_eq!(
        state
            .composition
            .as_ref()
            .map(ImeCompositionBinding::generation),
        Some(1)
    );
    assert_eq!(state.selection_bytes, 5..8);
    assert!(!state.can_send_kitty_associated_text());

    let (text, origin) = state.commit_text("结果").expect("组合提交应被接受");
    assert_eq!(text, "结果");
    assert_eq!(origin, ImeTextSource::Composition { generation });
    assert_eq!(state.binding, target);
    assert!(state.can_send_kitty_associated_text());
}

/// When switching or reconnecting, the old entities must be invalidated first; the old callbacks cannot enter the input channels of the new generation.
#[test]
fn invalidated_old_generation_cannot_retarget_commit() {
    let old_binding = ui_binding("session-a", "tab-a", "pane-a", 4);
    let new_binding = ui_binding("session-a", "tab-a", "pane-a", 5);
    let mut old_state = PaneInputState::new(old_binding.clone());
    old_state.update_composition("迟到", None);
    old_state.invalidate();

    assert_eq!(old_state.binding, old_binding);
    assert!(old_state.commit_text("旧提交").is_none());
    assert!(!old_state.can_send_kitty_associated_text());

    let mut new_state = PaneInputState::new(new_binding.clone());
    let (text, source) = new_state
        .commit_text("新文本")
        .expect("新 handler 可接收输入");
    assert_eq!(text, "新文本");
    assert_eq!(source, ImeTextSource::Plain);
    assert_eq!(new_state.binding, new_binding);
}

/// After explicitly canceling the composition, the normal text and the text associated with Kitty will be restored, without relying on time window predictions.
#[test]
fn cancelled_composition_restores_plain_input() {
    let target = ui_binding("session-a", "tab-a", "pane-a", 2);
    let mut state = PaneInputState::new(target);
    state.update_composition("未提交", None);
    assert!(!state.can_send_kitty_associated_text());

    state.cancel_composition();
    assert!(state.buffer.is_empty());
    assert!(state.can_send_kitty_associated_text());
    assert_eq!(
        state.commit_text("普通文本").unwrap().1,
        ImeTextSource::Plain
    );
}

/// The agent owner still carries the accurate SessionId, owner, and generation required for application-level verification.
#[test]
fn agent_binding_is_preserved_without_live_focus_lookup() {
    let target = agent_binding("session-agent", "agent-a", 8);
    let mut state = PaneInputState::new(target.clone());

    let committed = state
        .commit_text("agent 输入")
        .expect("Agent handler 可提交文本");
    assert_eq!(committed.1, ImeTextSource::Plain);
    assert_eq!(state.binding, target);
}

/// A late submission after a blur cannot be considered valid; only the new physical buttons that are focused again can be used for submission at that time.
///
/// @author kongweiguang
#[test]
fn blur_rejects_late_commit_until_matching_fresh_keydown() {
    let target = ui_binding("session-a", "tab-a", "pane-a", 4);
    let mut state = PaneInputState::new(target);
    state.update_composition("预编辑", None);

    state.lose_focus();
    assert!(state.commit_text("迟到提交").is_none());
    assert!(state.focus_loss_pending);

    state.note_plain_keydown_after_focus_loss(Some("新字符"));
    let (text, source) = state
        .commit_text("新字符")
        .expect("新焦点下同一按键的 plain 回调应可接受");
    assert_eq!(text, "新字符");
    assert_eq!(source, ImeTextSource::Plain);
    assert!(!state.focus_loss_pending);
}

/// When a new focus starts a new composition, a new generation will be created. The old pre-edits from the time of the blur will not contaminate it.
///
/// @author kongweiguang
#[test]
fn refocused_handler_can_start_a_new_composition() {
    let target = ui_binding("session-a", "tab-a", "pane-a", 4);
    let mut state = PaneInputState::new(target);
    let old_generation = state.update_composition("旧组合", None).unwrap();

    state.lose_focus();
    let new_generation = state.update_composition("新组合", None).unwrap();
    assert!(new_generation > old_generation);

    let (text, source) = state.commit_text("新提交").unwrap();
    assert_eq!(text, "新提交");
    assert_eq!(
        source,
        ImeTextSource::Composition {
            generation: new_generation
        }
    );
}

/// Terminal buttons only accept identical sessions, owners, and reconnect generations to prevent routing across tabs/splits/Agents.
///
/// @author kongweiguang
#[test]
fn focused_input_gate_requires_exact_binding_identity() {
    let original = ui_binding("session-a", "tab-a", "pane-a", 4);
    let other_tab = ui_binding("session-a", "tab-b", "pane-a", 4);
    let other_pane = ui_binding("session-a", "tab-a", "pane-b", 4);
    let other_generation = ui_binding("session-a", "tab-a", "pane-a", 5);
    let agent = agent_binding("session-a", "agent-a", 4);

    assert!(input_binding_is_focused(
        &original,
        &original,
        Some(&original),
        true
    ));
    for stale in [&other_tab, &other_pane, &other_generation, &agent] {
        assert!(!input_binding_is_focused(
            &original,
            &original,
            Some(stale),
            true
        ));
    }
    assert!(!input_binding_is_focused(
        &original,
        &original,
        Some(&original),
        false
    ));
}

/// The candidate frame projection rejects old generations and mismatched snapshot sessions, preventing the use of another pane cursor.
#[test]
fn cursor_projection_requires_exact_binding_and_session() {
    let original = ui_binding("session-a", "tab-a", "pane-a", 4);
    let reconnected = ui_binding("session-a", "tab-a", "pane-a", 5);
    let other_session = SessionId::parse("session-b").expect("测试 session id 有效");
    let session_a = SessionId::parse("session-a").expect("测试 session id 有效");

    assert!(projection_matches_binding(
        &original, &original, &session_a, true
    ));
    assert!(!projection_matches_binding(
        &original,
        &reconnected,
        &session_a,
        true
    ));
    assert!(!projection_matches_binding(
        &original,
        &original,
        &other_session,
        true
    ));
    assert!(!projection_matches_binding(
        &original, &original, &session_a, false
    ));
}

/// In UTF-16 encoding, the offset does not break up UTF-8 characters or emoji surrogate pairs. Character boundaries are preserved during the conversion process.
#[test]
fn utf16_selection_round_trip_keeps_unicode_boundaries() {
    let text = "A😀中";
    let bytes = utf16_range_to_bytes(text, 1..4);
    assert_eq!(bytes, 1..8);
    assert_eq!(bytes_to_utf16_range(text, bytes), 1..4);

    assert_eq!(utf16_range_to_bytes(text, 2..3), 1..5);
    assert_eq!(utf16_range_to_bytes(text, 99..101), text.len()..text.len());
}

/// When there is a blur, if there are incomplete IME combinations present, the Chinese punctuation marks or dead keys that are submitted after re-focusing should not be misinterpreted.
///
/// @author kongweiguang
#[test]
fn blur_without_composition_preserves_direct_text_commit_on_refocus() {
    let target = ui_binding("session-a", "tab-a", "pane-a", 1);
    let mut state = PaneInputState::new(target);

    state.lose_focus();
    assert!(!state.needs_focus_loss_cancellation());
    assert_eq!(
        state.commit_text("，"),
        Some(("，".to_owned(), ImeTextSource::Plain))
    );
}

/// Empty preedit must cancel any active composition instead of leaving a phantom token
/// that swallows keys or disables Kitty associated text while `marked_text_range` is None.
///
/// @author kongweiguang
#[test]
fn empty_preedit_cancels_composition_without_leaving_phantom_state() {
    let target = ui_binding("session-a", "tab-a", "pane-a", 7);
    let mut state = PaneInputState::new(target);

    assert!(state.update_composition("ni", None).is_some());
    assert!(state.composition.is_some());
    assert!(!state.can_send_kitty_associated_text());

    assert!(state.update_composition("", None).is_none());
    assert!(state.composition.is_none());
    assert!(state.buffer.is_empty());
    assert!(state.can_send_kitty_associated_text());
    assert_eq!(
        state.commit_text("a"),
        Some(("a".to_owned(), ImeTextSource::Plain))
    );

    // Windows may emit GCS_RESULTSTR followed by GCS_COMPSTR("") in the same message;
    // the trailing empty preedit must not re-enter composition mode.
    assert!(state.update_composition("nihao", None).is_some());
    assert_eq!(
        state.commit_text("你好").map(|(text, _)| text),
        Some("你好".to_owned())
    );
    assert!(state.update_composition("", None).is_none());
    assert!(state.composition.is_none());
    assert!(state.can_send_kitty_associated_text());
}

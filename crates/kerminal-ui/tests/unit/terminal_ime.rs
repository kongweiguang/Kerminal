//! Test the input method combination binding with a contract. Do not launch any native windows or create a terminal session.
//!
//! @author kongweiguang

#[path = "../../src/root/terminal_ime.rs"]
mod terminal_ime;

use kerminal_application::sessions::UiSessionBinding;
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::SessionOwner,
};
use terminal_ime::{ImeInputDecision, ImeTextSource, TerminalImeState};

/// Create targets with clear pane owners and session generators. The tests do not rely on the actual root state.
fn binding(session: &str, tab: &str, pane: &str, generation: u64) -> UiSessionBinding {
    UiSessionBinding {
        session_id: SessionId::parse(session).expect("测试 session id 有效"),
        owner: SessionOwner::Ui {
            tab_id: TabId::parse(tab).expect("测试 tab id 有效"),
            pane_id: PaneId::parse(pane).expect("测试 pane id 有效"),
        },
        session_generation: generation,
    }
}

/// Multiple updates to the same combination using the same token are allowed. Regular text cannot be repeatedly added to an active combination.
///
/// @author kongweiguang
#[test]
fn preedit_updates_keep_binding_and_commit_returns_original_target() {
    let target = binding("session-a", "tab-a", "pane-a", 4);
    let mut state = TerminalImeState::new(target.clone());

    let first = state.begin_or_update_composition();
    let updated = state.begin_or_update_composition();
    assert_eq!(first, updated);
    assert_eq!(
        state.accept_plain_text(Some(&target), "中文"),
        ImeInputDecision::CompositionActive
    );

    let decision = state.commit_composition(Some(&updated), Some(&target), "中文");
    let ImeInputDecision::Accepted(committed) = decision else {
        panic!("原绑定上的有效组合应可提交");
    };
    assert_eq!(committed.session, target);
    assert_eq!(committed.text, "中文");
    assert_eq!(
        committed.source,
        ImeTextSource::Composition { generation: 1 }
    );
}

/// After the generation reconnects or the pane owner experiences a blur, the old composition token cannot be accepted by the new target.
///
/// @author kongweiguang
#[test]
fn stale_composition_is_rejected_after_binding_changes() {
    let old_target = binding("session-a", "tab-a", "pane-a", 4);
    let new_target = binding("session-a", "tab-a", "pane-a", 5);
    let mut state = TerminalImeState::new(old_target.clone());
    let old_token = state.begin_or_update_composition();

    // Each handler is associated with a specific binding. When the target changes, the actual caller terminates the old handler and cancels the combination.
    let retired = state
        .cancel_for_focus_loss()
        .expect("失焦的旧 handler 应返回撤销 token");
    assert_eq!(retired, old_token);
    assert_eq!(
        state.commit_composition(Some(&old_token), Some(&new_target), "迟到文本"),
        ImeInputDecision::Stale {
            expected: old_target,
        }
    );
}

/// The old combination callback should not send the text to another session after the switch.
#[test]
fn old_session_commit_cannot_be_retargeted_to_new_focus() {
    let old_target = binding("session-a", "tab-a", "pane-a", 2);
    let new_target = binding("session-b", "tab-b", "pane-b", 1);
    let mut state = TerminalImeState::new(old_target.clone());
    let token = state.begin_or_update_composition();

    assert_eq!(
        state.commit_composition(Some(&token), Some(&new_target), "迟到提交"),
        ImeInputDecision::Stale {
            expected: old_target,
        }
    );
}

/// After the "Pane close" operation is performed to cancel the old token, the late callback cannot be cleared from the new combinations that start later.
///
/// @author kongweiguang
#[test]
fn stale_token_does_not_cancel_a_newer_composition() {
    let target = binding("session-a", "tab-a", "pane-a", 2);
    let mut state = TerminalImeState::new(target.clone());
    let old_token = state.begin_or_update_composition();
    assert_eq!(state.cancel_for_close(), Some(old_token.clone()));
    let current_token = state.begin_or_update_composition();

    assert!(current_token.generation() > old_token.generation());
    assert!(matches!(
        state.commit_composition(Some(&old_token), Some(&target), "旧文本"),
        ImeInputDecision::Stale { .. }
    ));
    assert_eq!(
        state.accept_plain_text(Some(&target), "duplicate"),
        ImeInputDecision::CompositionActive
    );
    assert!(matches!(
        state.commit_composition(Some(&current_token), Some(&target), "新文本"),
        ImeInputDecision::Accepted(_)
    ));
}

/// During the combination period, repeated ordinary texts are rejected. Only after the actual cancellation can the correct ordinary text be bound.
///
/// The production gate for the Kitty-associated text is covered separately by PaneInputState, to avoid testing the mirror state with a helper.
/// @author kongweiguang
#[test]
fn composition_suppresses_duplicate_text_but_plain_input_recovers_after_cancel() {
    let target = binding("session-a", "tab-a", "pane-a", 2);
    let mut state = TerminalImeState::new(target.clone());
    let _token = state.begin_or_update_composition();

    assert_eq!(
        state.accept_plain_text(Some(&target), "n"),
        ImeInputDecision::CompositionActive
    );
    assert_eq!(
        state.accept_plain_text(Some(&target), "duplicate"),
        ImeInputDecision::CompositionActive
    );

    assert!(state.cancel_for_close().is_some());
    assert!(matches!(
        state.accept_plain_text(Some(&target), "x"),
        ImeInputDecision::Accepted(_)
    ));
}

/// A handler that has lost its focus cannot rebind regular platform texts to the current focus.
#[test]
fn stale_handler_plain_text_is_not_retargeted() {
    let old_target = binding("session-a", "tab-a", "pane-a", 2);
    let new_target = binding("session-b", "tab-b", "pane-b", 1);
    let state = TerminalImeState::new(old_target.clone());

    assert_eq!(
        state.accept_plain_text(Some(&new_target), "unexpected"),
        ImeInputDecision::Stale {
            expected: old_target,
        }
    );
}

/// Text callbacks involving missing combined tokens cannot be disguised as valid IME commits.
#[test]
fn unbound_composition_commit_is_rejected() {
    let target = binding("session-a", "tab-a", "pane-a", 2);
    let mut state = TerminalImeState::new(target.clone());

    assert_eq!(
        state.commit_composition(None, Some(&target), "未绑定文本"),
        ImeInputDecision::Unbound
    );
}

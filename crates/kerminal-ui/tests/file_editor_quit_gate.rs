//! Pure state contract of the file editor quit gate; no window is started and no file I/O is executed.
//!
//! @author kongweiguang

use kerminal_ui::features::editor::{
    EditorQuitGate, EditorSaveFailureAction, EditorSaveSuccessAction, editor_save_failure_action,
    editor_save_success_action, evaluate_editor_quit_gate,
};

/// Loading must block immediate tab cleanup until a load success or failure callback advances the quit flow.
#[test]
fn loading_blocks_fast_quit() {
    assert_eq!(
        evaluate_editor_quit_gate(true, false, false, false),
        EditorQuitGate::WaitingForLoad
    );
}

/// An in-flight save must not bypass the result callback, lest closing the window lose the definitive commit outcome.
#[test]
fn saving_waits_for_a_definite_result() {
    assert_eq!(
        evaluate_editor_quit_gate(false, true, false, false),
        EditorQuitGate::WaitingForSave
    );
}

/// Dirty content is still retained after a save failure; the quit flow should return to per-file confirmation instead of auto-closing.
#[test]
fn failed_save_keeps_dirty_content_on_the_confirmation_path() {
    assert_eq!(
        evaluate_editor_quit_gate(false, false, false, true),
        EditorQuitGate::ConfirmUnsaved
    );
}

/// A revision conflict that can continue to confirmation keeps the close intent; other quit-save failures clear the Root pending intent.
#[test]
fn save_failure_preserves_only_explicit_conflict_resolution_intent() {
    assert_eq!(
        editor_save_failure_action(false, false, false, true),
        EditorSaveFailureAction::CancelQuitIntent
    );
    assert_eq!(
        editor_save_failure_action(false, false, true, false),
        EditorSaveFailureAction::CancelQuitIntent
    );
    assert_eq!(
        editor_save_failure_action(false, false, false, false),
        EditorSaveFailureAction::PreserveWorkspace
    );
    assert_eq!(
        editor_save_failure_action(true, true, false, false),
        EditorSaveFailureAction::ConfirmOverwrite
    );
    assert_eq!(
        editor_save_failure_action(true, false, true, false),
        EditorSaveFailureAction::ConfirmOverwrite
    );
    assert_eq!(
        editor_save_failure_action(true, false, false, true),
        EditorSaveFailureAction::ConfirmOverwrite
    );
    assert_eq!(
        editor_save_failure_action(true, false, false, false),
        EditorSaveFailureAction::PreserveWorkspace
    );
}

/// Immediate workspace close is allowed when all reads and saves have finished and no dirty content remains.
#[test]
fn clean_idle_workspace_can_quit_immediately() {
    assert_eq!(
        evaluate_editor_quit_gate(false, false, false, false),
        EditorQuitGate::Ready
    );
}

/// Even when the local buffer is clean, an unknown commit must be explicitly read back first; the quit fast path must not drop state.
#[test]
fn unknown_save_result_requires_readback_before_quit() {
    assert_eq!(
        evaluate_editor_quit_gate(false, false, true, false),
        EditorQuitGate::ReadbackRequired
    );
    assert_eq!(
        evaluate_editor_quit_gate(true, false, true, false),
        EditorQuitGate::WaitingForLoad
    );
}

/// Edits made during a save fall back to close-or-quit confirmation instead of being cleared along with the committed snapshot.
#[test]
fn edits_made_during_save_require_a_fresh_close_decision() {
    assert_eq!(
        editor_save_success_action(true, false, false, true),
        EditorSaveSuccessAction::ConfirmClose
    );
    assert_eq!(
        editor_save_success_action(true, true, true, true),
        EditorSaveSuccessAction::ConfirmQuit
    );
    assert_eq!(
        editor_save_success_action(false, false, true, true),
        EditorSaveSuccessAction::ConfirmQuit
    );
}

/// When the edit buffer is unchanged the original close-or-quit request still completes; a normal save always stays in the current tab.
#[test]
fn clean_save_completion_honors_the_requested_flow() {
    assert_eq!(
        editor_save_success_action(true, false, false, false),
        EditorSaveSuccessAction::Close
    );
    assert_eq!(
        editor_save_success_action(true, true, true, false),
        EditorSaveSuccessAction::CloseAndQuit
    );
    assert_eq!(
        editor_save_success_action(false, false, true, false),
        EditorSaveSuccessAction::ContinueQuit
    );
    assert_eq!(
        editor_save_success_action(false, false, false, false),
        EditorSaveSuccessAction::KeepOpen
    );
}

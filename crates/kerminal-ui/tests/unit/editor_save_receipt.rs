//! The editor saves the receipt and cancels the decision-making contract after cancellation.
//!
//! @author kongweiguang

use super::super::{EditorSaveFailureAction, EditorSaveSuccessAction};
use super::{save_failure_decision, save_success_action};

/// Before submission, if the cancel operation is performed, only the workspace will be retained. The intention to close and exit will be canceled after receiving the actual cancel confirmation.
#[test]
fn before_commit_cancel_preserves_the_editor_and_cancels_close_followups() {
    let decision = save_failure_decision(true, false, false, true, true, true);

    assert_eq!(decision.action, EditorSaveFailureAction::PreserveWorkspace);
    assert!(!decision.arm_close_after_readback);
    assert!(decision.cancel_followup_intents);
}

/// Even if a cancel request is received first, the submitted write will still be considered a successful transaction. However, the tag or application cannot be automatically closed in this case.
#[test]
fn after_commit_success_keeps_the_editor_open_after_cancel_request() {
    assert_eq!(
        save_success_action(true, true, true, true, false),
        EditorSaveSuccessAction::KeepOpen
    );
}

/// When the result is unknown, cancel the authorization and automatically read back the information. Users still need to take action within the visible editor to process the information.
#[test]
fn after_commit_unknown_does_not_reuse_cancelled_close_intent() {
    let decision = save_failure_decision(true, false, true, true, true, true);

    assert_eq!(decision.action, EditorSaveFailureAction::PreserveWorkspace);
    assert!(!decision.arm_close_after_readback);
    assert!(decision.cancel_followup_intents);
}

/// If the explicit save and close operation is not canceled, and an unknown result occurs, the owner will be retained, and the user will be asked to confirm the read-back operation.
#[test]
fn uncancelled_unknown_close_requires_readback_before_removal() {
    let decision = save_failure_decision(false, false, true, true, false, false);

    assert_eq!(decision.action, EditorSaveFailureAction::PreserveWorkspace);
    assert!(decision.arm_close_after_readback);
    assert!(!decision.cancel_followup_intents);
}

/// Even if there is a conflict in the confirmation report after the user cancels, the system cannot pop up an overlay to confirm and continue with the previous closure intention.
#[test]
fn cancelled_conflict_does_not_continue_with_overwrite_confirmation() {
    let decision = save_failure_decision(true, true, false, true, false, false);

    assert_eq!(decision.action, EditorSaveFailureAction::PreserveWorkspace);
    assert!(!decision.arm_close_after_readback);
    assert!(decision.cancel_followup_intents);
}

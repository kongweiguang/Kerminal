//! Test the independent state of the gate when exiting the preference page.
//!
//! @author kongweiguang

use super::{
    CloseGateAction, QuitDeferral, close_gate_action, quit_deferral,
    should_flush_settings_before_close,
};
use crate::features::preferences::{CloseRequest, DraftStatus};

/// Running synchronization transactions will be delayed until later, and the distinction between whether a cancellation request has been made will remain intact.
#[test]
fn sync_quit_gate_reports_running_and_cancellation_wait_states() {
    assert_eq!(
        quit_deferral(false, true, false, false, None, None),
        Some(QuitDeferral::SyncOperation {
            cancellation_requested: false,
        })
    );
    assert_eq!(
        quit_deferral(false, true, true, false, None, None),
        Some(QuitDeferral::SyncOperation {
            cancellation_requested: true,
        })
    );
}

/// Vault write operations cannot be discarded by the root window’s closing mechanism.
#[test]
fn vault_and_profile_transactions_defer_quit() {
    assert_eq!(
        quit_deferral(false, false, false, true, None, None),
        Some(QuitDeferral::VaultOperation)
    );
    assert_eq!(
        quit_deferral(true, false, false, false, None, None),
        Some(QuitDeferral::ProfileOperation)
    );
}

/// The configuration results are unknown and require explicit retrieval. These results will take precedence over any prompts related to normal saving processes.
#[test]
fn unknown_write_requires_readback_before_quit() {
    assert_eq!(
        quit_deferral(
            false,
            false,
            false,
            false,
            Some(DraftStatus::OutcomeUnknown),
            Some(DraftStatus::Saving),
        ),
        Some(QuitDeferral::OutcomeUnknown)
    );
    assert_eq!(
        quit_deferral(false, false, false, false, Some(DraftStatus::Saving), None),
        Some(QuitDeferral::Saving)
    );
}

/// When there are no background transactions occurring, and the draft state is either not saved or unknown, the exit guard can continue to check for dirty-close situations.
#[test]
fn clean_or_dirty_ready_drafts_do_not_get_misclassified_as_busy() {
    assert_eq!(
        quit_deferral(false, false, false, false, Some(DraftStatus::Ready), None),
        None
    );
    assert_eq!(
        quit_deferral(false, false, false, false, Some(DraftStatus::Failed), None),
        None
    );
}

/// The MCP search and close buttons reuse the same “dirty/save” gate mechanism. When saving something that is unknown, it is not allowed to skip the target page.
#[test]
fn navigation_close_gate_waits_confirms_or_proceeds_from_draft_state() {
    assert_eq!(
        close_gate_action(CloseRequest::WaitForSave, CloseRequest::CloseNow, false),
        CloseGateAction::Wait
    );
    assert_eq!(
        close_gate_action(CloseRequest::CloseNow, CloseRequest::ConfirmDiscard, false),
        CloseGateAction::ConfirmDiscard
    );
    assert_eq!(
        close_gate_action(CloseRequest::CloseNow, CloseRequest::CloseNow, true),
        CloseGateAction::ConfirmDiscard
    );
    assert_eq!(
        close_gate_action(CloseRequest::CloseNow, CloseRequest::CloseNow, false),
        CloseGateAction::Proceed
    );
}

/// The default setting for “flush” is effective for both “dirty” and “normal” situations. This means that the path used to save text that is still being processed, or text that cannot be saved, will not be blocked.
#[test]
fn settings_close_flushes_only_valid_dirty_snapshots() {
    assert!(should_flush_settings_before_close(
        Some(DraftStatus::Ready),
        true,
        false
    ));
    assert!(should_flush_settings_before_close(
        Some(DraftStatus::Failed),
        true,
        false
    ));
    assert!(!should_flush_settings_before_close(
        Some(DraftStatus::Ready),
        true,
        true
    ));
    assert!(!should_flush_settings_before_close(
        Some(DraftStatus::Saving),
        true,
        false
    ));
    assert!(!should_flush_settings_before_close(
        Some(DraftStatus::OutcomeUnknown),
        true,
        false
    ));
    assert!(!should_flush_settings_before_close(
        Some(DraftStatus::Ready),
        false,
        false
    ));
}

//! Set the autosave generation and test the solo flight request state machine.
//!
//! @author kongweiguang

use super::super::PreferencesPanel;
use super::super::changes::{
    SettingsRevisionAction, needs_settings_recovery_readback, should_resave_ready_self_write_echo,
};
use super::{SettingsAutosaveState, SettingsSaveRequest};
use crate::features::preferences::{ConfigDraft, DraftSnapshot, DraftStatus};
use kerminal_core::model::preferences::ConfigRevision;

/// Actively save and take over the same generation, thereby disabling its debounce timer. This ensures that rapid failures will not be retried when the debounce period expires.
///
/// @author kongweiguang
#[test]
fn explicit_save_cancels_same_generation_debounce_after_fast_failure() {
    let mut state = SettingsAutosaveState::default();
    let generation = state.edited();
    assert!(state.is_current(generation));
    let SettingsSaveRequest::Started(ticket) = state.request_save(generation) else {
        panic!("explicit save should start a request for the current edit")
    };
    assert!(!state.is_current(generation));
    assert_eq!(state.finish_save(ticket, false), None);
    assert!(!state.is_current(generation));

    // Explicit retries can still take over the current generation; the first request that has been completed will not retain an automatic retry timer.
    let SettingsSaveRequest::Started(retry) = state.request_save(generation) else {
        panic!("explicit retry should start after a known failure")
    };
    assert!(state.is_active(retry));
}

/// Subsequent edits will invalidate the previous timer, and expired generations cannot create save requests.
#[test]
fn later_edit_invalidates_an_older_debounce_generation() {
    let mut state = SettingsAutosaveState::default();
    let first = state.edited();
    let latest = state.edited();

    assert!(!state.is_current(first));
    assert!(state.is_current(latest));
    assert_eq!(state.request_save(first), SettingsSaveRequest::Stale);
}

/// When the current CAS task is not completed, only the most recently edited entries will be queued for processing. Only after receiving a confirmation message will the next write operation be allowed to proceed.
#[test]
fn edits_during_a_save_are_serialized_after_the_current_receipt() {
    let mut state = SettingsAutosaveState::default();
    let first_generation = state.edited();
    let SettingsSaveRequest::Started(first_ticket) = state.request_save(first_generation) else {
        panic!("first edit should start a save");
    };

    let latest_generation = state.edited();
    assert_eq!(
        state.request_save(latest_generation),
        SettingsSaveRequest::Queued
    );
    assert_eq!(
        state.finish_save(first_ticket, true),
        Some(latest_generation)
    );
    assert!(matches!(
        state.request_save(latest_generation),
        SettingsSaveRequest::Started(_)
    ));
}

/// After the editing process is completed and the task is saved, the watcher proceeds with the load generation process. Once the successful writing of the new value is confirmed, the watcher saves the new value into the queue again.
///
/// @author kongweiguang
#[test]
fn self_write_echo_resubmits_queued_edits_after_watcher_advanced_generation() {
    let initial_revision = ConfigRevision::from_sha256("initial".to_owned());
    let saved_revision = ConfigRevision::from_sha256("saved".to_owned());
    let mut draft = ConfigDraft::new(DraftSnapshot {
        value: "base".to_owned(),
        revision: Some(initial_revision),
    });
    draft.replace_value("submitted".to_owned()).unwrap();

    let mut autosave = SettingsAutosaveState::default();
    let submitted_generation = autosave.edited();
    let SettingsSaveRequest::Started(submitted_ticket) =
        autosave.request_save(submitted_generation)
    else {
        panic!("the submitted edit should start a save");
    };
    draft.begin_save().unwrap();

    draft
        .replace_value_during_save("follow-up".to_owned())
        .unwrap();
    let follow_up_generation = autosave.edited();
    assert_eq!(
        autosave.request_save(follow_up_generation),
        SettingsSaveRequest::Queued
    );

    // The watcher initiates read-back operations during the current CAS period and advances the panel generation.
    let save_generation = 1;
    let watcher_generation = save_generation + 1;
    let reconcile_watcher_change = save_generation != watcher_generation;
    assert!(reconcile_watcher_change);
    assert_eq!(
        PreferencesPanel::settings_revision_action(
            Some(DraftStatus::Saving),
            true,
            false,
            draft.revision().as_ref(),
            Some(&saved_revision),
        ),
        SettingsRevisionAction::Preserve
    );
    assert_eq!(
        PreferencesPanel::settings_revision_action(
            Some(DraftStatus::OutcomeUnknown),
            true,
            false,
            Some(&saved_revision),
            Some(&saved_revision),
        ),
        SettingsRevisionAction::Preserve
    );

    draft
        .save_succeeded(DraftSnapshot {
            value: "submitted".to_owned(),
            revision: Some(saved_revision.clone()),
        })
        .unwrap();
    assert_eq!(draft.status(), DraftStatus::Ready);
    assert_eq!(draft.value(), "follow-up");
    assert!(draft.is_dirty());
    assert_eq!(
        autosave.finish_save(
            submitted_ticket,
            draft.is_dirty() && !reconcile_watcher_change,
        ),
        None
    );

    let echo_action = PreferencesPanel::settings_revision_action(
        Some(draft.status()),
        draft.is_dirty(),
        false,
        draft.revision().as_ref(),
        Some(&saved_revision),
    );
    assert_eq!(echo_action, SettingsRevisionAction::SelfWriteEcho);
    assert!(should_resave_ready_self_write_echo(
        draft.status(),
        draft.is_dirty()
    ));
    assert!(!should_resave_ready_self_write_echo(
        DraftStatus::OutcomeUnknown,
        true
    ));
    assert!(!should_resave_ready_self_write_echo(
        DraftStatus::ExternalConflict,
        true
    ));

    autosave.invalidate_pending();
    let resumed_generation = autosave.current_generation();
    let SettingsSaveRequest::Started(resumed_ticket) = autosave.request_save(resumed_generation)
    else {
        panic!("the confirmed self-write echo should resume the latest edit");
    };
    draft.begin_save().unwrap();
    assert!(autosave.is_active(resumed_ticket));
    assert_eq!(draft.pending_save_value(), Some(&"follow-up".to_owned()));
    assert_eq!(draft.revision(), &Some(saved_revision));
}

/// The continuation of the queue is disabled due to unknown conflicts or outcomes. Additionally, the old receipts cannot be used to process the new requests after the reload operation.
#[test]
fn blocked_result_drops_queued_work_and_reset_rejects_late_receipts() {
    let mut state = SettingsAutosaveState::default();
    let first_generation = state.edited();
    let SettingsSaveRequest::Started(first_ticket) = state.request_save(first_generation) else {
        panic!("first edit should start a save");
    };
    let queued_generation = state.edited();
    assert_eq!(
        state.request_save(queued_generation),
        SettingsSaveRequest::Queued
    );
    assert_eq!(state.finish_save(first_ticket, false), None);

    let second_generation = state.edited();
    let SettingsSaveRequest::Started(second_ticket) = state.request_save(second_generation) else {
        panic!("new request should start after the blocked result is handled");
    };
    state.reset();
    assert!(!state.is_active(second_ticket));
    assert_eq!(state.finish_save(second_ticket, true), None);
    assert!(!state.is_current(second_generation));
}

/// After reading-back confirms the old submission, the newer edits establish a new single-flight CAS based on the confirmed new revision.
///
/// @author kongweiguang
#[test]
fn unknown_readback_confirmation_resubmits_preserved_follow_up() {
    let first_revision = ConfigRevision::from_sha256("first".to_owned());
    let confirmed_revision = ConfigRevision::from_sha256("confirmed".to_owned());
    let mut draft = ConfigDraft::new(DraftSnapshot {
        value: "base".to_owned(),
        revision: Some(first_revision),
    });
    draft.replace_value("submitted".to_owned()).unwrap();

    let mut autosave = SettingsAutosaveState::default();
    let submitted_generation = autosave.edited();
    let SettingsSaveRequest::Started(submitted_ticket) =
        autosave.request_save(submitted_generation)
    else {
        panic!("the first edit should start a save");
    };
    draft.begin_save().unwrap();

    draft
        .replace_value_during_save("follow-up".to_owned())
        .unwrap();
    let follow_up_generation = autosave.edited();
    assert_eq!(
        autosave.request_save(follow_up_generation),
        SettingsSaveRequest::Queued
    );
    draft.save_outcome_unknown().unwrap();
    assert_eq!(autosave.finish_save(submitted_ticket, false), None);

    draft
        .confirm_outcome_unknown(DraftSnapshot {
            value: "submitted".to_owned(),
            revision: Some(confirmed_revision.clone()),
        })
        .unwrap();
    assert_eq!(draft.value(), "follow-up");
    assert!(draft.is_dirty());

    autosave.invalidate_pending();
    let fresh_generation = autosave.current_generation();
    assert!(matches!(
        autosave.request_save(fresh_generation),
        SettingsSaveRequest::Started(_)
    ));
    draft.begin_save().unwrap();
    assert_eq!(draft.pending_save_value(), Some(&"follow-up".to_owned()));
    assert_eq!(draft.revision(), &Some(confirmed_revision));
}

/// After a safe rebase, the merged value uses the remote revision to initiate a new CAS process. The timer from before the conflict is no longer used.
///
/// @author kongweiguang
#[test]
fn external_rebase_resubmits_merged_value_with_remote_revision() {
    let base_revision = ConfigRevision::from_sha256("base".to_owned());
    let remote_revision = ConfigRevision::from_sha256("remote".to_owned());
    let mut draft = ConfigDraft::new(DraftSnapshot {
        value: "base".to_owned(),
        revision: Some(base_revision),
    });
    draft.replace_value("local".to_owned()).unwrap();
    assert!(draft.mark_external_change());

    let mut autosave = SettingsAutosaveState::default();
    let stale_generation = autosave.edited();
    assert!(
        draft
            .rebase(
                DraftSnapshot {
                    value: "remote".to_owned(),
                    revision: Some(remote_revision.clone()),
                },
                "merged".to_owned(),
            )
            .is_ok()
    );
    autosave.invalidate_pending();
    assert!(!autosave.is_current(stale_generation));

    let fresh_generation = autosave.current_generation();
    assert!(matches!(
        autosave.request_save(fresh_generation),
        SettingsSaveRequest::Started(_)
    ));
    draft.begin_save().unwrap();
    assert_eq!(draft.pending_save_value(), Some(&"merged".to_owned()));
    assert_eq!(draft.revision(), &Some(remote_revision));
}

/// Each reopening only attempts to read from those entries that are marked as “unknown/conflict”. Normal failures and normal edits do not expand the range of entries that can be read again.
///
/// @author kongweiguang
#[test]
fn opening_preferences_retries_only_unknown_or_conflicted_readback() {
    assert!(needs_settings_recovery_readback(
        DraftStatus::OutcomeUnknown
    ));
    assert!(needs_settings_recovery_readback(
        DraftStatus::ExternalConflict
    ));
    assert!(!needs_settings_recovery_readback(DraftStatus::Ready));
    assert!(!needs_settings_recovery_readback(DraftStatus::Failed));
    assert!(!needs_settings_recovery_readback(DraftStatus::Saving));
}

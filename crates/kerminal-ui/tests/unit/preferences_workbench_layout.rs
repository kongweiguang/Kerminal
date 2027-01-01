//! The bounded relationships in the layout and the settings of the draft gate regression; they do not replace the Root or the native layout acceptance.
//!
//! @author kongweiguang

use super::{WorkbenchLayoutRequests, workbench_layout_save_ready};
use crate::features::preferences::{ConfigDraft, DraftSnapshot, DraftStatus};
use kerminal_application::{
    PublicErrorCode,
    preferences::{SettingsSnapshot, WorkbenchLayoutSettings},
};

/// Using markers of different legal sizes, this approach allows for comparisons to be made only between typed facts, without relying on window or pixel measurements.
///
/// @author kongweiguang
fn layout(width: u16) -> WorkbenchLayoutSettings {
    WorkbenchLayoutSettings {
        host_sidebar_width: width,
        ..WorkbenchLayoutSettings::default()
    }
}

/// Automatic writing only accepts files that have been loaded and are in a clean state. Any protected files cannot be modified in any way.
///
/// @author kongweiguang
#[test]
fn layout_save_requires_clean_ready_draft() {
    assert!(workbench_layout_save_ready(
        Some(DraftStatus::Ready),
        false,
        false,
        false,
        false,
    ));
    for status in [
        None,
        Some(DraftStatus::Saving),
        Some(DraftStatus::Failed),
        Some(DraftStatus::ExternalConflict),
        Some(DraftStatus::OutcomeUnknown),
    ] {
        assert!(!workbench_layout_save_ready(
            status, false, false, false, false
        ));
    }
    for flags in [
        (true, false, false, false),
        (false, true, false, false),
        (false, false, true, false),
        (false, false, false, true),
    ] {
        assert!(!workbench_layout_save_ready(
            Some(DraftStatus::Ready),
            flags.0,
            flags.1,
            flags.2,
            flags.3,
        ));
    }
}

/// Only the value that has not been sent is retained. New gestures during transit are neither written concurrently nor replace the old requests.
///
/// @author kongweiguang
#[test]
fn pending_layout_coalesces_and_old_success_preserves_newer_intent() {
    let mut requests = WorkbenchLayoutRequests::default();
    requests.request(layout(200));
    let a = requests.request(layout(220));
    let sent_a = requests.begin().expect("one pending intent");
    assert_eq!(sent_a.request_id, a);
    assert_eq!(sent_a.layout, layout(220));

    requests.request(layout(240));
    let b = requests.request(layout(260));
    assert!(requests.begin().is_none());
    assert_eq!(requests.finish(true).expect("receipt A").request_id, a);
    assert!(requests.has_pending());

    let sent_b = requests.begin().expect("latest pending intent");
    assert_eq!(sent_b.request_id, b);
    assert_ne!(a, b);
    assert_eq!(sent_b.layout, layout(260));
    assert_eq!(requests.finish(true).expect("receipt B").request_id, b);
    assert!(!requests.has_pending());
}

/// The save operation failed. Even if it is read as “Ready” later, it cannot be automatically replayed. The new explicit gestures are still subject to the original, unknown gate restrictions.
///
/// @author kongweiguang
#[test]
fn failure_preserves_latest_intent_and_requires_explicit_authority() {
    let mut requests = WorkbenchLayoutRequests::default();
    let a = requests.request(layout(220));
    requests.begin().expect("intent A");
    let b = requests.request(layout(260));
    assert_eq!(requests.finish(false).expect("failed A").request_id, a);
    assert_eq!(requests.pending.as_ref().expect("retained B").request_id, b);
    assert!(
        requests.begin().is_none(),
        "Ready alone cannot clear the fence"
    );

    let c = requests.request(layout(280));
    assert!(!workbench_layout_save_ready(
        Some(DraftStatus::OutcomeUnknown),
        true,
        false,
        false,
        false,
    ));
    assert!(workbench_layout_save_ready(
        Some(DraftStatus::Ready),
        false,
        false,
        false,
        false,
    ));
    let sent = requests
        .begin()
        .expect("new explicit intent after readback");
    assert_eq!(sent.request_id, c);
    assert_eq!(sent.layout, layout(280));
}

/// If there are no later gestures, the failure value cannot be lost. Explicit checks for differences are not written down; only when the values are completely identical will the existing configuration facts be confirmed.
///
/// @author kongweiguang
#[test]
fn explicit_readback_confirms_only_matching_retained_layout() {
    let mut requests = WorkbenchLayoutRequests::default();
    let request_id = requests.request(layout(260));
    requests.begin().expect("layout save");
    requests.finish(false).expect("failed receipt");
    assert!(requests.has_pending());
    assert!(requests.confirm_readback(&layout(220)).is_none());
    assert!(
        requests.begin().is_none(),
        "different readback cannot authorize a write"
    );
    let confirmed = requests
        .confirm_readback(&layout(260))
        .expect("matching fact");
    assert_eq!(confirmed.request_id, request_id);
    assert!(!requests.has_pending());
    assert!(requests.begin().is_none());
}

/// The receipt saved through regular settings cannot be collected in vain; when there is no ongoing layout, the final intention remains unchanged.
///
/// @author kongweiguang
#[test]
fn unrelated_settings_receipt_does_not_consume_queued_layout() {
    let mut requests = WorkbenchLayoutRequests::default();
    let request_id = requests.request(layout(260));
    assert!(requests.finish(true).is_none());
    assert!(requests.finish(false).is_none());
    assert_eq!(
        requests.pending.as_ref().expect("queued").request_id,
        request_id
    );
    assert!(!requests.blocked_after_failure);
}

/// Don’t modify the dirty draft; after successful completion, simply confirm the snapshot to advance the revision, and then proceed with the subsequent layout intentions.
///
/// @author kongweiguang
#[test]
fn existing_draft_owns_cas_and_keeps_unrelated_edits_out_of_layout_save() {
    let baseline = SettingsSnapshot::default();
    let mut draft = ConfigDraft::new(DraftSnapshot {
        value: baseline.clone(),
        revision: 1_u64,
    });
    let mut edited = baseline.clone();
    edited.terminal.show_tab_numbers = !edited.terminal.show_tab_numbers;
    draft.replace_value(edited.clone()).expect("edit");
    assert!(!workbench_layout_save_ready(
        Some(draft.status()),
        draft.is_dirty(),
        false,
        false,
        false,
    ));
    assert_eq!(draft.value(), &edited);
    assert_eq!(draft.revision(), &1);
    draft.discard_changes().expect("explicit discard");

    let mut requests = WorkbenchLayoutRequests::default();
    let a = requests.request(layout(260));
    let intent = requests.begin().expect("intent after discard");
    let mut candidate = draft.value().clone();
    candidate.workbench_layout = intent.layout;
    draft
        .replace_value(candidate.clone())
        .expect("layout-only candidate");
    draft.begin_save().expect("same settings CAS lifecycle");
    let b = requests.request(layout(280));
    assert!(!workbench_layout_save_ready(
        Some(draft.status()),
        draft.is_dirty(),
        false,
        false,
        false,
    ));
    draft
        .save_succeeded(DraftSnapshot {
            value: candidate,
            revision: 2,
        })
        .expect("application-confirmed receipt");
    assert_eq!(requests.finish(true).expect("receipt A").request_id, a);
    assert_eq!(draft.revision(), &2);
    assert!(!draft.is_dirty());
    assert_eq!(draft.value().terminal, baseline.terminal);
    assert!(workbench_layout_save_ready(
        Some(draft.status()),
        draft.is_dirty(),
        false,
        false,
        false,
    ));
    assert_eq!(requests.begin().expect("queued B").request_id, b);
}

/// When the layout has not been sent yet, the result of any subsequent settings writes that are unknown or conflicting must also retain the fence. It cannot be written based on the watcher being ready.
///
/// @author kongweiguang
#[test]
fn unresolved_ordinary_settings_write_also_fences_queued_layout() {
    for code in [PublicErrorCode::Conflict, PublicErrorCode::OutcomeUnknown] {
        let mut requests = WorkbenchLayoutRequests::default();
        let request_id = requests.request(layout(260));
        requests.block_on_settings_error(code);
        assert!(
            requests.finish(false).is_none(),
            "no layout write was attempted"
        );
        assert!(requests.has_pending());
        assert!(
            requests.begin().is_none(),
            "readback Ready is not replay authority"
        );
        assert_eq!(
            requests
                .confirm_readback(&layout(260))
                .expect("explicit equal readback")
                .request_id,
            request_id,
        );
        assert!(!requests.has_pending());
    }
}

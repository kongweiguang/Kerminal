//! Rules for combining workspace file access permissions with file system permissions.
//!
//! @author kongweiguang

use super::{
    clean_tab_can_reload_without_confirmation, editor_file_full_path,
    editor_tab_generation_matches, effective_readonly, user_reload_request_is_available,
};
use kerminal_core::model::files::editor::EditorPhase;

/// Verifying the read-only policy only serves to restrict permissions. Editing the workspace does not circumvent the read-only restrictions imposed by the provider.
#[test]
fn workspace_access_never_loosens_file_system_readonly() {
    assert!(effective_readonly(true, false));
    assert!(effective_readonly(false, true));
    assert!(!effective_readonly(false, false));
}

/// Dirty/Conflict/Unknown tags can still be read back from the original confirmation process. Saving any of these tags may still require further confirmation, so new reloads must be avoided.
///
/// @author kongweiguang
#[test]
fn user_reload_request_preserves_existing_confirmation_and_io_owners() {
    assert!(user_reload_request_is_available(
        false,
        false,
        false,
        [None]
    ));
    assert!(!user_reload_request_is_available(
        true,
        false,
        false,
        [None]
    ));
    assert!(!user_reload_request_is_available(
        false,
        true,
        false,
        [None]
    ));
    assert!(!user_reload_request_is_available(
        false,
        false,
        true,
        [None]
    ));
    assert!(!user_reload_request_is_available(
        false,
        false,
        false,
        [Some(EditorPhase::Saving)],
    ));
}

/// Only the currently buffered data that is in the “Clean/Ready” state can be read back. Data that is in the “Unknown”, “Conflict”, “Loading”, or “Closed” states remains unprocessed.
///
/// @author kongweiguang
#[test]
fn clean_ready_reload_skips_confirmation_only_when_safe() {
    assert!(clean_tab_can_reload_without_confirmation(
        Some(EditorPhase::Ready),
        false,
        true,
        false,
        false,
    ));
    for (phase, dirty, has_editor, loading, close_pending) in [
        (Some(EditorPhase::Ready), true, true, false, false),
        (Some(EditorPhase::Ready), false, false, false, false),
        (Some(EditorPhase::Conflict), false, true, false, false),
        (Some(EditorPhase::OutcomeUnknown), false, true, false, false),
        (Some(EditorPhase::Failed), false, true, false, false),
        (Some(EditorPhase::Saving), false, true, false, false),
        (Some(EditorPhase::Ready), false, true, true, false),
        (Some(EditorPhase::Ready), false, true, false, true),
        (None, false, false, false, false),
    ] {
        assert!(!clean_tab_can_reload_without_confirmation(
            phase,
            dirty,
            has_editor,
            loading,
            close_pending,
        ));
    }
}

/// The save receipt of A may still trigger confirmation. Even if B is in the Ready state, it cannot preempt the same layer confirmation slot. After the cleanup is completed, the entry can be resumed.
///
/// @author kongweiguang
#[test]
fn another_tab_save_blocks_reload_confirmation_until_receipt_finishes() {
    assert!(!user_reload_request_is_available(
        false,
        false,
        false,
        [Some(EditorPhase::Saving), Some(EditorPhase::Ready)],
    ));
    assert!(user_reload_request_is_available(
        false,
        false,
        false,
        [Some(EditorPhase::Ready), Some(EditorPhase::Ready)],
    ));
}

/// The right-click menu only applies to the same editor tag that is still alive in the captured generation. It becomes ineffective if the editor is closed or reopened.
///
/// @author kongweiguang
#[test]
fn editor_tab_actions_require_the_captured_load_generation() {
    assert!(editor_tab_generation_matches(Some(7), 7));
    assert!(!editor_tab_generation_matches(Some(8), 7));
    assert!(!editor_tab_generation_matches(None, 7));
}

/// The copy operation only takes the path text of the endpoint, without saving any information about the remote identity or protocol in the clipboard.
///
/// @author kongweiguang
#[test]
fn editor_file_copy_path_uses_endpoint_path_only() {
    let endpoint = kerminal_core::model::files::FileEndpoint::Remote {
        host_id: kerminal_core::model::identity::HostId::parse("ssh-host-1")
            .expect("valid test host id"),
        path: kerminal_core::model::files::RemotePath::parse("/srv/app/notes.txt")
            .expect("valid remote path"),
    };
    assert_eq!(
        editor_file_full_path(&endpoint).as_deref(),
        Some("/srv/app/notes.txt")
    );
}

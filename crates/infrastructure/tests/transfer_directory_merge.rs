//! Regression tests for per-item merge semantics in directory transfers.
//!
//! @author kongweiguang

use kerminal_domain::files::FileEntryKind;

#[path = "../src/files/transfer/merge.rs"]
mod merge;

use merge::{DirectoryMergeAction, DirectoryMergeError, decide_directory_merge};

/// New directories and new files each enter the creation flow.
#[test]
fn absent_destination_creates_source_entry() {
    assert_eq!(
        decide_directory_merge(FileEntryKind::Directory, None),
        Ok(DirectoryMergeAction::CreateDirectory),
    );
    assert_eq!(
        decide_directory_merge(FileEntryKind::File, None),
        Ok(DirectoryMergeAction::CreateFile),
    );
}

/// Same-named directories merge recursively; same-named files are replaced atomically and independently.
#[test]
fn matching_destinations_merge_by_item_type() {
    assert_eq!(
        decide_directory_merge(FileEntryKind::Directory, Some(FileEntryKind::Directory),),
        Ok(DirectoryMergeAction::MergeDirectory),
    );
    assert_eq!(
        decide_directory_merge(FileEntryKind::File, Some(FileEntryKind::File)),
        Ok(DirectoryMergeAction::ReplaceFile),
    );
}

/// Directory merge has no delete/replace-tree variant, so target-only entries are preserved.
#[test]
fn merge_contract_never_plans_deleting_destination_only_entries() {
    let actions = [
        decide_directory_merge(FileEntryKind::Directory, None),
        decide_directory_merge(FileEntryKind::Directory, Some(FileEntryKind::Directory)),
        decide_directory_merge(FileEntryKind::File, None),
        decide_directory_merge(FileEntryKind::File, Some(FileEntryKind::File)),
    ];

    assert!(actions.into_iter().all(|action| action.is_ok()));
}

/// File/directory type conflicts fail explicitly; overwrite semantics never replace the other side's object type.
#[test]
fn mismatched_destination_type_is_rejected() {
    assert_eq!(
        decide_directory_merge(FileEntryKind::Directory, Some(FileEntryKind::File)),
        Err(DirectoryMergeError::TargetTypeMismatch),
    );
    assert_eq!(
        decide_directory_merge(FileEntryKind::File, Some(FileEntryKind::Directory)),
        Err(DirectoryMergeError::TargetTypeMismatch),
    );
}

/// Symlinks and special files are neither followed nor unpacked, preventing escapes from the user-selected directory tree.
#[test]
fn unsupported_source_kinds_are_rejected() {
    assert_eq!(
        decide_directory_merge(FileEntryKind::Symlink, None),
        Err(DirectoryMergeError::UnsupportedSourceType),
    );
    assert_eq!(
        decide_directory_merge(FileEntryKind::Other, None),
        Err(DirectoryMergeError::UnsupportedSourceType),
    );
}

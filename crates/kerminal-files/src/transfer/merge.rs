//! Per-item merge decisions for directory copies; only same-named files are replaced, and content unique to the target directory is never deleted.
//!
//! @author kongweiguang

use kerminal_core::model::files::FileEntryKind;

/// Minimal commit action after a source item is matched against a target item, with no delete or whole-tree replacement options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryMergeAction {
    CreateDirectory,
    MergeDirectory,
    CreateFile,
    ReplaceFile,
}

/// File type conflicts and unsupported source types must abort that item's commit while preserving other already-confirmed results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryMergeError {
    TargetTypeMismatch,
    UnsupportedSourceType,
}

/// Chooses the directory merge action for one source item; items unique to the target never enter the decision set, so they cannot be silently deleted.
pub fn decide_directory_merge(
    source: FileEntryKind,
    destination: Option<FileEntryKind>,
) -> Result<DirectoryMergeAction, DirectoryMergeError> {
    match (source, destination) {
        (FileEntryKind::Directory, None) => Ok(DirectoryMergeAction::CreateDirectory),
        (FileEntryKind::Directory, Some(FileEntryKind::Directory)) => {
            Ok(DirectoryMergeAction::MergeDirectory)
        }
        (FileEntryKind::Directory, Some(_)) => Err(DirectoryMergeError::TargetTypeMismatch),
        (FileEntryKind::File, None) => Ok(DirectoryMergeAction::CreateFile),
        (FileEntryKind::File, Some(FileEntryKind::File)) => Ok(DirectoryMergeAction::ReplaceFile),
        (FileEntryKind::File, Some(_)) => Err(DirectoryMergeError::TargetTypeMismatch),
        (FileEntryKind::Symlink | FileEntryKind::Other, _) => {
            Err(DirectoryMergeError::UnsupportedSourceType)
        }
    }
}

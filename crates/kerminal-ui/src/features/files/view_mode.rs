//! The pure display mode of the file workspace; actual file operations are still performed by the same FileService/TransferService.
//!
//! @author kongweiguang

use kerminal_core::model::files::FileEntryKind;

/// The list shares file endpoints and transmission queues with the lazy tree, without copying any business state data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum FilesViewMode {
    #[default]
    List,
    Tree,
}

/// The file list filtering only affects the visible collections, and does not alter the directory reading results or the identity selected for the endpoint.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum FileEntryFilter {
    #[default]
    All,
    Files,
    Directories,
}

impl FileEntryFilter {
    /// Special items are still categorized under “All”; the number of files and directories only includes those of the exact type specified.
    ///
    /// @author kongweiguang
    pub(super) fn matches(self, kind: FileEntryKind) -> bool {
        match self {
            Self::All => true,
            Self::Files => kind == FileEntryKind::File,
            Self::Directories => kind == FileEntryKind::Directory,
        }
    }
}

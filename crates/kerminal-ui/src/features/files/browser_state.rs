//! It involves the state containers for the left and right file browsing panels, the keyboard focus, as well as rules governing sorting and navigation history.
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc};

use gpui_kit::{
    Entity, Pixels, Size, Subscription, base::VirtualListScrollHandle, component::input::InputState,
};
use kerminal_core::model::files::{DirectoryListing, FileEndpoint, FileEntry};
use kerminal_core::preferences::InterfaceDensity;
use tokio_util::sync::CancellationToken;

/// Cache the sorted/filtered directory snapshots and the list of ordered file names, ensuring that the scrolling/hovering frames of the ten-thousand-level directories maintain zero full allocation.
///
/// @author kongweiguang
#[derive(Clone)]
pub(super) struct BrowserProjection {
    pub(super) all_count: usize,
    pub(super) file_count: usize,
    pub(super) directory_count: usize,
    pub(super) entries: Rc<Vec<FileEntry>>,
    pub(super) ordered_names: Arc<Vec<String>>,
}

struct BrowserProjectionCacheEntry {
    listing_revision: u64,
    directory: FileEndpoint,
    sort: FileSort,
    entry_filter: view_mode::FileEntryFilter,
    show_hidden_files: bool,
    projection: BrowserProjection,
}

type BrowserRowSizesCacheEntry = (usize, u32, Rc<Vec<Size<Pixels>>>);

use super::{endpoint_same_filesystem, selection, tree, view_mode};

/// The restoration and read-back operations require that the target still exists. However, it is possible that the target has not yet been transferred to the parent directory.
///
/// @author kongweiguang
pub(super) enum PendingSelection {
    Required(String),
    IfPresent(String),
}

/// The left and right panels each manage their respective directories and selections. Switching between them does not require the re-establishment of any background transmission tasks.
pub(super) struct BrowserPanel {
    pub(super) endpoint: FileEndpoint,
    /// The cancellation of root directory reading is independent of the lifecycle of the subtree requests in FileTreeBrowser.
    pub(super) root_request_cancellation: Option<RootDirectoryRequestCancellation>,
    /// The directory requested by the user is being read into memory. Before a successful response is returned, the endpoint still refers to the old, already committed directory location.
    pub(super) requested_endpoint: Option<FileEndpoint>,
    pub(super) listing: Option<DirectoryListing>,
    pub(super) selected: Option<FileEntry>,
    pub(super) selection: selection::FileSelection,
    /// Only one list focus handle is held on each side, and the virtual row scrolling uses the same composite control for focusing.
    pub(super) list_focus_handle: Option<gpui_kit::FocusHandle>,
    pub(super) keyboard_focus: FileListKeyboardFocus,
    pub(super) pending_selection: Option<PendingSelection>,
    /// After reading-back the write operations on tree directories (such as chmod), the selection can be restored using the complete endpoint. The root list name is not borrowed for matching purposes.
    pub(super) pending_tree_selection: Option<FileEndpoint>,
    pub(super) path_input: Option<Entity<InputState>>,
    pub(super) path_input_endpoint: Option<String>,
    pub(super) _path_subscription: Option<Subscription>,
    pub(super) loading: bool,
    pub(super) directory_error: Option<String>,
    /// Even after a failure in reading the data, the original request still points to the same resource. Retries cannot revert to the submitted directories that were previously retained in the old list.
    pub(super) failed_directory: Option<FileEndpoint>,
    /// Only those handshake qualifications that can still be renewed recently are considered. The original request will be retried with these qualifications.
    pub(super) host_key_endpoint: Option<FileEndpoint>,
    pub(super) generation: u64,
    listing_revision: u64,
    pub(super) tree: tree::FileTreeBrowser,
    pub(super) tree_widget: Option<tree::TreeWidget>,
    pub(super) list_scroll: VirtualListScrollHandle,
    pub(super) sort: FileSort,
    pub(super) entry_filter: view_mode::FileEntryFilter,
    pub(super) navigation_history: NavigationHistory,
    /// Pure render cache: Only recreated when the directory, sorting, filtering, or hiding options change. It does not trigger `cx.notify()`.
    projection_cache: RefCell<Option<BrowserProjectionCacheEntry>>,
    /// Cache the `Size` array to ensure O(1) reuse for steady-state scrolling/hovering operations, with minimal allocation overhead.
    row_sizes_cache: RefCell<Option<BrowserRowSizesCacheEntry>>,
}

pub(super) struct RootDirectoryRequestCancellation {
    pub(super) generation: u64,
    pub(super) cancellation: CancellationToken,
}

/// The keyboard shortcuts are associated with directories and file names. The scrolling and sorting functions of the virtual list do not retain any focus on individual lines.
///
/// @author kongweiguang
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct FileListKeyboardFocus {
    directory: Option<FileEndpoint>,
    pub(super) active_name: Option<String>,
}

/// Bind keyboard events to the target, order, and size of the drawing frame. This prevents the mixing of different snapshots during zooming or directory switching.
///
/// @author kongweiguang
pub(super) struct FileListNavigation<'a> {
    pub(super) side: usize,
    pub(super) generation: u64,
    pub(super) directory: &'a FileEndpoint,
    pub(super) ordered_names: &'a [String],
    pub(super) row_height: f32,
}

/// The row height of all file list items is uniformly set to `UiMetrics::row_height`, ensuring that the list matches exactly the row height of the tree structure.
///
/// @author kongweiguang
pub(super) fn file_list_row_height(density: InterfaceDensity) -> f32 {
    crate::theme::UiMetrics::resolve(density, gpui_kit::px(16.))
        .row_height
        .as_f32()
}

/// Supports paging by adjacent items, based on viewport positions, as well as navigation to the beginning and end of the list. Paging preserves a line of context at the end of the list, and the list boundaries are constrained accordingly.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FileListMovement {
    Previous,
    Next,
    PagePrevious { visible_rows: usize },
    PageNext { visible_rows: usize },
    First,
    Last,
}

impl FileListKeyboardFocus {
    /// When the directory’s identity changes, active files are cleared; refreshing within the same directory will involve reading back from visible items and then clipping them.
    ///
    /// @author kongweiguang
    pub(super) fn reset_for_directory(&mut self, directory: &FileEndpoint) {
        if self.directory.as_ref() != Some(directory) {
            self.directory = Some(directory.clone());
            self.active_name = None;
        }
    }

    /// After reading-back, clear any disappeared items to prevent old file names from becoming the starting point for the next range movement.
    ///
    /// @author kongweiguang
    pub(super) fn retain_visible(&mut self, directory: &FileEndpoint, visible_names: &[String]) {
        self.reset_for_directory(directory);
        if self
            .active_name
            .as_ref()
            .is_some_and(|name| !visible_names.iter().any(|visible| visible == name))
        {
            self.active_name = None;
        }
    }

    /// Hit the stable name bound to the current directory with the mouse or keyboard, rather than the temporary index of the virtual row.
    ///
    /// @author kongweiguang
    pub(super) fn set_active(
        &mut self,
        directory: &FileEndpoint,
        name: &str,
        visible_names: &[String],
    ) {
        self.retain_visible(directory, visible_names);
        if visible_names.iter().any(|visible| visible == name) {
            self.active_name = Some(name.to_owned());
        }
    }

    /// Move the active item based on the current projection position. Page through the content, keeping the context intact by reducing the number of lines in the viewport by one. In case of an empty viewport, at least one line should be added to the viewport.
    ///
    /// @author kongweiguang
    pub(super) fn move_active(
        &mut self,
        directory: &FileEndpoint,
        visible_names: &[String],
        movement: FileListMovement,
    ) -> Option<usize> {
        self.retain_visible(directory, visible_names);
        let last = visible_names.len().checked_sub(1)?;
        let current = self
            .active_name
            .as_ref()
            .and_then(|active| visible_names.iter().position(|name| name == active));
        let next = match movement {
            FileListMovement::Previous => current.map_or(last, |index| index.saturating_sub(1)),
            FileListMovement::Next => current.map_or(0, |index| index.saturating_add(1).min(last)),
            FileListMovement::PagePrevious { visible_rows } => current.map_or(last, |index| {
                index.saturating_sub(visible_rows.saturating_sub(1).max(1))
            }),
            FileListMovement::PageNext { visible_rows } => current.map_or(0, |index| {
                index
                    .saturating_add(visible_rows.saturating_sub(1).max(1))
                    .min(last)
            }),
            FileListMovement::First => 0,
            FileListMovement::Last => last,
        };
        self.active_name = Some(visible_names[next].clone());
        Some(next)
    }

    /// It only reports the activity status of items in the current directory that are still in the current projection, for review by those responsible for rendering and operations.
    ///
    /// @author kongweiguang
    pub(super) fn active_name<'a>(
        &'a self,
        directory: &FileEndpoint,
        visible_names: &[String],
    ) -> Option<&'a str> {
        if self.directory.as_ref() != Some(directory) {
            return None;
        }
        self.active_name
            .as_deref()
            .filter(|active| visible_names.iter().any(|name| name == active))
    }

    /// Switch to a file system with no visible targets, and cancel any activities related to the old path.
    ///
    /// @author kongweiguang
    pub(super) fn clear(&mut self) {
        self.directory = None;
        self.active_name = None;
    }
}

/// Each browsing side only records whether the current path has ever left the initial directory. The shared workspace then decides whether to apply the local starting directory of the host machine.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct NavigationHistory {
    pub(super) current: FileEndpoint,
    moved: bool,
}

impl NavigationHistory {
    /// The current directory is the initial directory during initialization.
    ///
    /// @author kongweiguang
    pub(super) fn new(endpoint: FileEndpoint) -> Self {
        Self {
            current: endpoint,
            moved: false,
        }
    }

    /// When switching between connection identities, the directory is reset to its initial state. This prevents the old target from affecting the determination made by the shared workspace.
    ///
    /// @author kongweiguang
    pub(super) fn reset(&mut self, endpoint: FileEndpoint) {
        self.current = endpoint;
        self.moved = false;
    }

    /// Only when the directory is actually changed does it indicate that the current path has been left. Reopening the same directory does not affect this determination.
    ///
    /// @author kongweiguang
    pub(super) fn push(&mut self, endpoint: FileEndpoint) {
        if self.current == endpoint {
            return;
        }
        self.current = endpoint;
        self.moved = true;
    }

    /// Non-initial directories are used as default locations when a host is bound for the first time.
    ///
    /// @author kongweiguang
    pub(super) fn is_initial(&self) -> bool {
        !self.moved
    }
}

/// The compact file column indicates whether differentiation is enabled, whether the file system has been switched, whether the local browsing location is retained, and whether the explicit SSH directory is followed.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CompactTargetUpdateAction {
    Unavailable,
    BindTarget,
    PreservePath,
    FollowDirectory,
    Unchanged,
}

/// The local terminal shares the same file system. Switching between the local Tab or CWD interfaces does not overwrite manually created directories. SSH still relies on host-based verification and respects any explicit configuration settings.
///
/// @author kongweiguang
pub(super) fn compact_target_update_action(
    previous_terminal: Option<&FileEndpoint>,
    browser_endpoint: &FileEndpoint,
    next_terminal: Option<&FileEndpoint>,
    follow_directory: bool,
) -> CompactTargetUpdateAction {
    let Some(next_terminal @ (FileEndpoint::Local { .. } | FileEndpoint::Remote { .. })) =
        next_terminal
    else {
        return CompactTargetUpdateAction::Unavailable;
    };
    if previous_terminal == Some(next_terminal) {
        return CompactTargetUpdateAction::Unchanged;
    }
    let same_filesystem = previous_terminal
        .is_some_and(|previous| endpoint_same_filesystem(previous, next_terminal))
        && endpoint_same_filesystem(browser_endpoint, next_terminal);
    if !same_filesystem {
        CompactTargetUpdateAction::BindTarget
    } else if !follow_directory || matches!(next_terminal, FileEndpoint::Local { .. }) {
        CompactTargetUpdateAction::PreservePath
    } else if browser_endpoint == next_terminal {
        CompactTargetUpdateAction::Unchanged
    } else {
        CompactTargetUpdateAction::FollowDirectory
    }
}

/// The shared workspace initially displays the local directory. Only when the remote directory is selected for the first time and the left-side navigation panel remains at the initial path, will the local directory of the host be used as the starting point.
///
/// @author kongweiguang
pub(super) fn should_apply_shared_host_local_start(
    host_picker_enabled: bool,
    right_target_unselected: bool,
    left_endpoint: &FileEndpoint,
    left_path_is_initial: bool,
    left_host_locked: bool,
) -> bool {
    host_picker_enabled
        && right_target_unselected
        && matches!(left_endpoint, FileEndpoint::Local { .. })
        && left_path_is_initial
        && !left_host_locked
}

/// Both ends of the central workbench must be clearly selected to prevent internal placeholders from being used as sources or targets for transmission.
///
/// @author kongweiguang
pub(super) fn can_transfer_to_other_side(
    host_picker_enabled: bool,
    target_unselected: [bool; 2],
    source_side: usize,
) -> bool {
    source_side < 2 && (!host_picker_enabled || !target_unselected.into_iter().any(|value| value))
}

/// The sorting of files is only performed within each respective dashboard. This ensures that view-related sorting does not interfere with the processing of frozen transfer targets.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct FileSort {
    pub(super) column: FileSortColumn,
    pub(super) descending: bool,
}

/// Sorting is only available for names, sizes, and modification times that actually exist.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum FileSortColumn {
    #[default]
    Name,
    Size,
    Modified,
}

impl FileSort {
    /// If you click on the same column multiple times, the order of elements will be reversed. When selecting a new column, the selection will start from ascending order. The principle of prioritizing directories remains unchanged.
    ///
    /// @author kongweiguang
    pub(super) fn toggle(&mut self, column: FileSortColumn) {
        if self.column == column {
            self.descending = !self.descending;
        } else {
            self.column = column;
            self.descending = false;
        }
    }
}

impl BrowserPanel {
    /// The new root will replace the old owner, and the same token will be handed over to the application executor to cancel the provider.
    ///
    /// @author kongweiguang
    pub(super) fn begin_root_request_cancellation(&mut self, generation: u64) -> CancellationToken {
        self.cancel_root_request_cancellation();
        let cancellation = CancellationToken::new();
        self.root_request_cancellation = Some(RootDirectoryRequestCancellation {
            generation,
            cancellation: cancellation.clone(),
        });
        cancellation
    }

    /// When the target becomes invalid, the tab is closed, or the panel is dropped, a synchronization notification is sent to the root provider. This does not affect the cancellation status of the child trees.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_root_request_cancellation(&mut self) {
        if let Some(request) = self.root_request_cancellation.take() {
            request.cancellation.cancel();
        }
    }

    /// Only the root read owner who matches the criteria is being cleared. Old receipts that are outdated cannot be removed using the current request token.
    ///
    /// @author kongweiguang
    pub(super) fn finish_root_request_cancellation(&mut self, generation: u64) {
        if self
            .root_request_cancellation
            .as_ref()
            .is_some_and(|request| request.generation == generation)
        {
            self.root_request_cancellation = None;
        }
    }

    /// The new panel distinguishes between lists that have been submitted and empty requests. It also avoids inheriting from old viewport targets, thereby preventing any potential issues related to cross-directory inheritance.
    ///
    /// @author kongweiguang
    pub(super) fn new(endpoint: FileEndpoint) -> Self {
        let navigation_history = NavigationHistory::new(endpoint.clone());
        Self {
            endpoint,
            root_request_cancellation: None,
            requested_endpoint: None,
            listing: None,
            selected: None,
            selection: selection::FileSelection::default(),
            list_focus_handle: None,
            keyboard_focus: FileListKeyboardFocus::default(),
            pending_selection: None,
            pending_tree_selection: None,
            path_input: None,
            path_input_endpoint: None,
            _path_subscription: None,
            loading: false,
            directory_error: None,
            failed_directory: None,
            host_key_endpoint: None,
            generation: 0,
            listing_revision: 0,
            tree: tree::FileTreeBrowser::default(),
            tree_widget: None,
            list_scroll: VirtualListScrollHandle::new(),
            sort: FileSort::default(),
            entry_filter: view_mode::FileEntryFilter::default(),
            navigation_history,
            projection_cache: RefCell::new(None),
            row_sizes_cache: RefCell::new(None),
        }
    }

    /// Write to or clear the directory list uniformly, and increment `listing_revision` accordingly. This ensures that the projection cache remains up-to-date, avoiding any issues caused by repeated use of the same allocator’s address.
    ///
    /// @author kongweiguang
    pub(super) fn set_listing(&mut self, listing: Option<DirectoryListing>) {
        self.listing = listing;
        self.listing_revision = self.listing_revision.wrapping_add(1);
        self.projection_cache.borrow_mut().take();
    }

    /// Reuse or reconstruct the filter sorting projection of the current directory as needed; zero cloning, zero sorting, and zero string copying when steady-state rendering hits the cache.
    ///
    /// @author kongweiguang
    pub(super) fn cached_projection(
        &self,
        listing: Option<&DirectoryListing>,
        show_hidden_files: bool,
        is_hidden: impl Fn(&FileEntry) -> bool,
        compare: impl Fn(&FileEntry, &FileEntry, FileSort) -> std::cmp::Ordering,
    ) -> BrowserProjection {
        let Some(listing) = listing else {
            self.projection_cache.borrow_mut().take();
            return BrowserProjection {
                all_count: 0,
                file_count: 0,
                directory_count: 0,
                entries: Rc::new(Vec::new()),
                ordered_names: Arc::new(Vec::new()),
            };
        };
        if let Some(cached) = self.projection_cache.borrow().as_ref()
            && cached.listing_revision == self.listing_revision
            && cached.directory == listing.directory
            && cached.sort == self.sort
            && cached.entry_filter == self.entry_filter
            && cached.show_hidden_files == show_hidden_files
        {
            return cached.projection.clone();
        }
        let mut all_count = 0usize;
        let mut file_count = 0usize;
        let mut directory_count = 0usize;
        let mut entries = Vec::with_capacity(listing.entries.len());
        for entry in &listing.entries {
            if !show_hidden_files && is_hidden(entry) {
                continue;
            }
            all_count += 1;
            match entry.kind {
                kerminal_core::model::files::FileEntryKind::File => file_count += 1,
                kerminal_core::model::files::FileEntryKind::Directory => directory_count += 1,
                _ => {}
            }
            if self.entry_filter.matches(entry.kind) {
                entries.push(entry.clone());
            }
        }
        entries.sort_by(|left, right| compare(left, right, self.sort));
        let ordered_names = Arc::new(
            entries
                .iter()
                .map(|entry| entry.name.clone())
                .collect::<Vec<_>>(),
        );
        let projection = BrowserProjection {
            all_count,
            file_count,
            directory_count,
            entries: Rc::new(entries),
            ordered_names,
        };
        *self.projection_cache.borrow_mut() = Some(BrowserProjectionCacheEntry {
            listing_revision: self.listing_revision,
            directory: listing.directory.clone(),
            sort: self.sort,
            entry_filter: self.entry_filter,
            show_hidden_files,
            projection: projection.clone(),
        });
        projection
    }

    /// Reuse or reconstruct the virtual list row height array as needed. With the same number of rows and row heights, O(1) reference cloning is achieved.
    ///
    /// @author kongweiguang
    pub(super) fn cached_row_sizes(
        &self,
        visible_len: usize,
        row_height: f32,
    ) -> Rc<Vec<Size<Pixels>>> {
        let bits = row_height.to_bits();
        if let Some((len, cached_bits, sizes)) = self.row_sizes_cache.borrow().as_ref()
            && *len == visible_len
            && *cached_bits == bits
        {
            return Rc::clone(sizes);
        }
        let sizes = Rc::new(vec![
            gpui_kit::size(
                gpui_kit::px(1.),
                gpui_kit::px(row_height)
            );
            visible_len
        ]);
        *self.row_sizes_cache.borrow_mut() = Some((visible_len, bits, Rc::clone(&sizes)));
        sizes
    }
}

impl Drop for BrowserPanel {
    /// When the panel is released, the reading of the root directory and its subdirectories is canceled, preventing the closed views from continuing to have remote access.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        self.cancel_root_request_cancellation();
        self.tree.cancel_pending_requests();
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/files_browser_cache.rs"]
mod cache_tests;

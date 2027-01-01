//! The file tree utilizes an lazy directory cache, along with an endpoint-level selection model.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui_kit::base::{TreeItem, TreeState};
use gpui_kit::{Context, Entity, Subscription};
use kerminal_core::model::files::{DirectoryListing, FileEndpoint, FileEntry, FileEntryKind};
use tokio_util::sync::CancellationToken;

use super::selection::SelectionGesture;

/// Each endpoint only caches its direct sub-items; the next level of directories is only retrieved through FileService when necessary.
#[derive(Default)]
pub(super) struct FileTreeBrowser {
    root: Option<FileEndpoint>,
    root_generation: u64,
    revision: u64,
    next_request_id: u64,
    next_node_id: u64,
    directories: HashMap<FileEndpoint, TreeDirectoryState>,
    expanded: HashSet<FileEndpoint>,
    selected: HashSet<FileEndpoint>,
    anchor: Option<FileEndpoint>,
    focused: Option<FileEndpoint>,
    node_ids: HashMap<TreeNodeKey, String>,
    node_by_id: HashMap<String, TreeNode>,
}

#[derive(Clone)]
enum TreeDirectoryState {
    Unloaded,
    Loading {
        request_id: u64,
        cancellation: Arc<TreeRequestCancellation>,
    },
    Loaded(Vec<FileEntry>),
    Failed(String),
}

/// The snapshot does not have a loading variant intentionally. Cross-view transfers cannot transfer sub-directories that are canceled by the owner.
#[derive(Clone, Debug)]
enum TreeDirectorySnapshot {
    Unloaded,
    Loaded(Vec<FileEntry>),
    Failed(String),
}

/// Only the domain browsing information related to the tree is saved. New views will generate separate node IDs, TreeState values, and subscriptions.
#[derive(Clone, Debug)]
pub(super) struct FileTreeContextSnapshot {
    root: FileEndpoint,
    directories: HashMap<FileEndpoint, TreeDirectorySnapshot>,
    expanded: HashSet<FileEndpoint>,
    selected: HashSet<FileEndpoint>,
    anchor: Option<FileEndpoint>,
    focused: Option<FileEndpoint>,
}

impl FileTreeContextSnapshot {
    /// Before restoration, verify the entire cache file system. It is not possible to include data from another target in the subtree snapshot.
    ///
    /// @author kongweiguang
    pub(super) fn is_for_directory(&self, directory: &FileEndpoint) -> bool {
        self.root == *directory
            && self.directories.iter().all(|(endpoint, state)| {
                endpoint.same_filesystem(directory)
                    && match state {
                        TreeDirectorySnapshot::Loaded(entries) => entries
                            .iter()
                            .all(|entry| entry.endpoint.same_filesystem(directory)),
                        TreeDirectorySnapshot::Unloaded | TreeDirectorySnapshot::Failed(_) => true,
                    }
            })
    }

    /// The current item in the panel may be located in a nested directory that is not fully expanded. It’s important to avoid misjudging it as inactive simply by checking the root listing.
    ///
    /// @author kongweiguang
    pub(super) fn contains_entry(&self, selected: &FileEntry) -> bool {
        self.directories.values().any(|state| matches!(state, TreeDirectorySnapshot::Loaded(entries) if entries.contains(selected)))
    }
}

/// Map the tree rows back to the complete endpoint; retry saving the directory target to which the placeholder row belongs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TreeNode {
    Entry(FileEndpoint),
    Retry(FileEndpoint),
    Placeholder,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TreeNodeKey {
    Entry(FileEndpoint),
    Placeholder {
        directory: FileEndpoint,
        kind: PlaceholderKind,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PlaceholderKind {
    Unloaded,
    Loading,
    Empty,
    Failed,
}

/// Virtual trees operate based on complete endpoints; they do not use the basename to retrieve file information.
#[derive(Clone, Default)]
pub(super) struct TreeNodeMap {
    pub(super) entries: HashMap<FileEndpoint, FileEntry>,
    pub(super) nodes: HashMap<String, TreeNode>,
    pub(super) visible_endpoints: Vec<FileEndpoint>,
    pub(super) selected: HashSet<FileEndpoint>,
}

/// One projection is used for both updating the TreeState and rendering virtual rows. This ensures that the order of items in the list remains consistent, preventing any conflicts between range selection and other operations.
pub(super) struct TreeProjection {
    pub(super) items: Vec<TreeItem>,
    pub(super) nodes: TreeNodeMap,
    pub(super) focused_id: Option<String>,
    pub(super) revision: u64,
}

/// For batch file transfer, only those root items that are not overwritten by selected directories will be retained. The number of items to be merged is also clearly indicated.
pub(super) struct TreeTransferSelectionPlan {
    pub(super) roots: Vec<FileEntry>,
    pub(super) included_descendants: usize,
}

/// Each side independently maintains its own state and subscriptions to the GPUI virtual tree, ensuring that the left and right panels do not share the same focus or trigger the same events.
pub(super) struct TreeWidget {
    pub(super) state: Entity<TreeState>,
    pub(super) node_map: TreeNodeMap,
    pub(super) projected_revision: u64,
    _event_subscription: Subscription,
    _observer_subscription: Subscription,
}

impl TreeWidget {
    /// Subscribers can individually enable/disable the display of events and keyboard focus changes. This ensures that the GPUI Tree only keeps track of the interactive focus.
    ///
    /// @author kongweiguang
    pub(super) fn new(
        side: usize,
        state: Entity<TreeState>,
        cx: &mut Context<super::FilesPane>,
    ) -> Self {
        let event_subscription = cx.subscribe(&state, move |pane, tree, event, cx| {
            pane.handle_tree_event(side, tree, event.clone(), cx);
        });
        let observer_subscription = cx.observe(&state, move |pane, tree, cx| {
            pane.handle_tree_focus_changed(side, tree, cx);
        });
        Self {
            state,
            node_map: TreeNodeMap::default(),
            projected_revision: u64::MAX,
            _event_subscription: event_subscription,
            _observer_subscription: observer_subscription,
        }
    }
}

/// The cancel can occur before the executor future starts. First, mark it as invalid, and then bind the supervision token.
#[derive(Default)]
pub(super) struct TreeRequestCancellation {
    cancelled: AtomicBool,
    task_token: Mutex<Option<CancellationToken>>,
}

impl TreeRequestCancellation {
    /// Bind the token of the supervisor executor to tree reading; requests canceled in advance will be stopped immediately during binding.
    ///
    /// @author kongweiguang
    pub(super) fn bind_task_token(&self, token: CancellationToken) {
        let cancel_now = {
            let mut task_token = self
                .task_token
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.cancelled.load(Ordering::Acquire) {
                true
            } else {
                *task_token = Some(token.clone());
                false
            }
        };
        if cancel_now {
            token.cancel();
        }
    }

    /// Cancel the reading of the current subdirectory. This will only affect this reading, and does not close the SSH lease or other file tasks.
    ///
    /// @author kongweiguang
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let task_token = self
            .task_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(token) = task_token {
            token.cancel();
        }
    }
}

impl FileTreeBrowser {
    /// The completed lazy cache can be copied, but any loading node will explicitly reject the transfer. The original request will still be handled by the source view.
    ///
    /// @author kongweiguang
    pub(super) fn capture_context(&self) -> Option<FileTreeContextSnapshot> {
        let root = self.root.clone()?;
        let directories = self
            .directories
            .iter()
            .map(|(endpoint, state)| {
                let state = match state {
                    TreeDirectoryState::Loading { .. } => return None,
                    TreeDirectoryState::Unloaded => TreeDirectorySnapshot::Unloaded,
                    TreeDirectoryState::Loaded(entries) => {
                        TreeDirectorySnapshot::Loaded(entries.clone())
                    }
                    TreeDirectoryState::Failed(error) => {
                        TreeDirectorySnapshot::Failed(error.clone())
                    }
                };
                Some((endpoint.clone(), state))
            })
            .collect::<Option<HashMap<_, _>>>()?;
        Some(FileTreeContextSnapshot {
            root,
            directories,
            expanded: self.expanded.clone(),
            selected: self.selected.clone(),
            anchor: self.anchor.clone(),
            focused: self.focused.clone(),
        })
    }

    /// The new model is reconstructed from pure values, without using the old node mappings or request generations. As a result, the delayed responses from the old views are not received by the input interface.
    ///
    /// @author kongweiguang
    pub(super) fn from_context(snapshot: FileTreeContextSnapshot, generation: u64) -> Self {
        Self {
            root: Some(snapshot.root),
            root_generation: generation,
            revision: 1,
            directories: snapshot
                .directories
                .into_iter()
                .map(|(endpoint, state)| {
                    let state = match state {
                        TreeDirectorySnapshot::Unloaded => TreeDirectoryState::Unloaded,
                        TreeDirectorySnapshot::Loaded(entries) => {
                            TreeDirectoryState::Loaded(entries)
                        }
                        TreeDirectorySnapshot::Failed(error) => TreeDirectoryState::Failed(error),
                    };
                    (endpoint, state)
                })
                .collect(),
            expanded: snapshot.expanded,
            selected: snapshot.selected,
            anchor: snapshot.anchor,
            focused: snapshot.focused,
            ..Self::default()
        }
    }

    /// When tags are restored, the existing tree cache and selected tags will be retained. However, sub-directory requests from old tags cannot be written to the current generation.
    ///
    /// @author kongweiguang
    pub(super) fn rebind_generation(&mut self, generation: u64) {
        self.cancel_pending_requests();
        self.root_generation = generation;
    }

    /// When the root directory request starts, it cancels the reading of subdirectories in the previous generation and advances the generation. This process ensures that related directories are refreshed, preserving any existing expansions and caches to avoid flickering or folding.
    ///
    /// @author kongweiguang
    pub(super) fn begin_root_request(&mut self, _endpoint: &FileEndpoint, generation: u64) {
        self.cancel_pending_requests();
        self.root_generation = generation;
        self.touch();
    }

    /// Update the cache using the verified root directory information. Retain any existing expanded
    /// collections and subtrees that need to be reread. Remove the old subdirectory caches so that
    /// the caller can selectively reread the expanded directories as needed. Return the number of
    /// choices that became invalid due to the root directory refresh operation; the caller should
    /// provide appropriate feedback accordingly.
    ///
    /// @author kongweiguang
    pub(super) fn set_root_listing(
        &mut self,
        directory: FileEndpoint,
        generation: u64,
        entries: Vec<FileEntry>,
        show_hidden: bool,
    ) -> usize {
        if self.root_generation != generation {
            return 0;
        }

        let same_root = self.root.as_ref() == Some(&directory);
        let selected_before = self.selected.len();
        if !same_root {
            self.clear_cached_tree();
            self.root = Some(directory.clone());
        } else {
            let root_directories = entries
                .iter()
                .filter(|entry| entry.kind == FileEntryKind::Directory)
                .map(|entry| entry.endpoint.clone())
                .collect::<HashSet<_>>();
            self.expanded.retain(|expanded| {
                root_directories.contains(expanded)
                    || root_directories
                        .iter()
                        .any(|root_dir| is_descendant_endpoint(expanded, root_dir))
            });
            self.directories
                .retain(|cached_directory, _| cached_directory == &directory);
        }

        self.root = Some(directory.clone());
        self.root_generation = generation;
        self.directories
            .insert(directory, TreeDirectoryState::Loaded(entries));
        self.prune_selection_preserving_pending_expanded(show_hidden);
        self.touch();
        selected_before.saturating_sub(self.selected.len())
    }

    /// Marking individual expanded subdirectories requires re-reading the data. This ensures that changes such as renaming, deleting, or modifying permissions can be applied locally, without causing the entire tree to collapse.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_directory_for_refresh(&mut self, endpoint: &FileEndpoint) -> bool {
        if self.root.as_ref() == Some(endpoint) || !self.is_directory_entry(endpoint) {
            return false;
        }
        if let Some(TreeDirectoryState::Loading { cancellation, .. }) =
            self.directories.get(endpoint)
        {
            cancellation.cancel();
        }
        self.directories
            .insert(endpoint.clone(), TreeDirectoryState::Unloaded);
        self.touch();
        true
    }

    /// Returns the directly sub directories that are currently expanded but not yet loaded, within the specified parent directory. These directories can be reread in an incremental manner after the root directory or parent directory has been fully loaded.
    ///
    /// @author kongweiguang
    pub(super) fn expanded_unloaded_children(&self, parent: &FileEndpoint) -> Vec<FileEndpoint> {
        let Some(TreeDirectoryState::Loaded(entries)) = self.directories.get(parent) else {
            return Vec::new();
        };
        entries
            .iter()
            .filter(|entry| {
                entry.kind == FileEntryKind::Directory
                    && self.expanded.contains(&entry.endpoint)
                    && matches!(
                        self.directories.get(&entry.endpoint),
                        None | Some(TreeDirectoryState::Unloaded)
                    )
            })
            .map(|entry| entry.endpoint.clone())
            .collect()
    }

    /// Read the inert directory of the specified generation. The same directory will not be requested again during loading or when it is already cached.
    ///
    /// @author kongweiguang
    pub(super) fn begin_directory_request(
        &mut self,
        endpoint: &FileEndpoint,
        generation: u64,
    ) -> Option<(u64, Arc<TreeRequestCancellation>)> {
        if self.root_generation != generation || !self.is_directory_entry(endpoint) {
            return None;
        }
        match self.directories.get(endpoint) {
            Some(TreeDirectoryState::Loading { .. } | TreeDirectoryState::Loaded(_)) => {
                return None;
            }
            Some(TreeDirectoryState::Unloaded | TreeDirectoryState::Failed(_)) | None => {}
        }

        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        let request_id = self.next_request_id;
        let cancellation = Arc::new(TreeRequestCancellation::default());
        self.directories.insert(
            endpoint.clone(),
            TreeDirectoryState::Loading {
                request_id,
                cancellation: Arc::clone(&cancellation),
            },
        );
        self.touch();
        Some((request_id, cancellation))
    }

    /// Only results that still belong to the current generation and match the request id will be accepted. Any errors will be retained in the directory row for explicit retry.
    ///
    /// @author kongweiguang
    pub(super) fn complete_directory_request(
        &mut self,
        endpoint: &FileEndpoint,
        generation: u64,
        request_id: u64,
        show_hidden: bool,
        result: Result<DirectoryListing, String>,
    ) -> bool {
        if self.root_generation != generation
            || !matches!(
                self.directories.get(endpoint),
                Some(TreeDirectoryState::Loading {
                    request_id: current,
                    ..
                }) if *current == request_id
            )
        {
            return false;
        }

        let state = match result {
            Ok(listing)
                if listing.directory == *endpoint
                    && listing.entries.iter().all(|entry| {
                        super::parent_endpoint(&entry.endpoint).as_ref() == Some(endpoint)
                            && super::endpoint_name(&entry.endpoint).as_deref()
                                == Some(entry.name.as_str())
                    }) =>
            {
                let child_directories = listing
                    .entries
                    .iter()
                    .filter(|entry| entry.kind == FileEntryKind::Directory)
                    .map(|entry| entry.endpoint.clone())
                    .collect::<HashSet<_>>();
                self.expanded.retain(|expanded| {
                    !is_descendant_endpoint(expanded, endpoint)
                        || child_directories.contains(expanded)
                        || child_directories
                            .iter()
                            .any(|child| is_descendant_endpoint(expanded, child))
                });
                let stale_directories = self
                    .directories
                    .keys()
                    .filter(|cached| {
                        is_descendant_endpoint(cached, endpoint)
                            && !child_directories.contains(*cached)
                            && !child_directories
                                .iter()
                                .any(|child| is_descendant_endpoint(cached, child))
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                for stale in stale_directories {
                    if let Some(TreeDirectoryState::Loading { cancellation, .. }) =
                        self.directories.remove(&stale)
                    {
                        cancellation.cancel();
                    }
                }
                TreeDirectoryState::Loaded(listing.entries)
            }
            Ok(_) => TreeDirectoryState::Failed(
                locale::text(
                    "服务返回了不同目录，点击重试",
                    "The file service returned a different directory. Click to retry.",
                )
                .to_string(),
            ),
            Err(message) => TreeDirectoryState::Failed(message),
        };
        self.directories.insert(endpoint.clone(), state);
        self.prune_selection_preserving_pending_expanded(show_hidden);
        self.touch();
        true
    }

    /// Records the actual collapsed state of the GPUI tree. When collapsed, any child items are also cleared from the selection list, ensuring that only visible items are processed during batch operations.
    ///
    /// @author kongweiguang
    pub(super) fn collapse(&mut self, endpoint: &FileEndpoint) -> usize {
        self.expanded.remove(endpoint);
        self.expanded
            .retain(|candidate| !is_descendant_endpoint(candidate, endpoint));
        for (directory, state) in &mut self.directories {
            if (directory == endpoint || is_descendant_endpoint(directory, endpoint))
                && let TreeDirectoryState::Loading { cancellation, .. } = state
            {
                cancellation.cancel();
                *state = TreeDirectoryState::Unloaded;
            }
        }
        let before = self.selected.len();
        self.selected.retain(|candidate| {
            candidate == endpoint || !is_descendant_endpoint(candidate, endpoint)
        });
        if self
            .anchor
            .as_ref()
            .is_some_and(|anchor| is_descendant_endpoint(anchor, endpoint))
        {
            self.anchor = None;
        }
        if self
            .focused
            .as_ref()
            .is_some_and(|focused| is_descendant_endpoint(focused, endpoint))
        {
            self.focused = Some(endpoint.clone());
        }
        self.touch();
        before.saturating_sub(self.selected.len())
    }

    /// Keep the expansion markers intact, so that the already read sub-directories can be used directly from the cache when expanded again.
    ///
    /// @author kongweiguang
    pub(super) fn expand(&mut self, endpoint: &FileEndpoint) {
        if self.expanded.insert(endpoint.clone()) {
            self.touch();
        }
    }

    /// Setting a complete endpoint as the tree focus does not affect the Ctrl/Shift batch selection set.
    ///
    /// @author kongweiguang
    pub(super) fn set_focused(&mut self, endpoint: Option<FileEndpoint>) {
        self.focused = endpoint;
    }

    /// Read the actual FileEntry from the cache. Exact matching is required for the endpoint; no downgrading will occur if there are duplicate basenames.
    ///
    /// @author kongweiguang
    pub(super) fn entry(&self, endpoint: &FileEndpoint) -> Option<FileEntry> {
        self.directories.values().find_map(|state| match state {
            TreeDirectoryState::Loaded(entries) => entries
                .iter()
                .find(|entry| &entry.endpoint == endpoint)
                .cloned(),
            _ => None,
        })
    }

    /// To obtain the expanded order of the entire tree, range selection, and batch operations all utilize this depth-first order.
    ///
    /// @author kongweiguang
    pub(super) fn visible_endpoints(&self, show_hidden: bool) -> Vec<FileEndpoint> {
        let Some(root) = self.root.as_ref() else {
            return Vec::new();
        };
        let Some(TreeDirectoryState::Loaded(entries)) = self.directories.get(root) else {
            return Vec::new();
        };
        let mut visible = Vec::new();
        let mut visited = HashSet::new();
        self.collect_visible(entries, show_hidden, &mut visible, &mut visited);
        visible
    }

    /// The actual items selected are returned in the order of their visibility. Those that are hidden or folded will not be included in the batch action.
    ///
    /// @author kongweiguang
    pub(super) fn selected_entries(&self, show_hidden: bool) -> Vec<FileEntry> {
        self.visible_endpoints(show_hidden)
            .into_iter()
            .filter(|endpoint| self.selected.contains(endpoint))
            .filter_map(|endpoint| self.entry(&endpoint))
            .collect()
    }

    /// The tree structure is folded into actual root items to be transmitted; the order of selected complete endpoints and loaded DFSs remains unchanged.
    ///
    /// @author kongweiguang
    pub(super) fn transfer_selection_plan(&self, show_hidden: bool) -> TreeTransferSelectionPlan {
        let selected = self.selected_entries(show_hidden);
        let selected_count = selected.len();
        let selected_directories = selected
            .iter()
            .filter(|entry| entry.kind == FileEntryKind::Directory)
            .map(|entry| entry.endpoint.clone())
            .collect::<HashSet<_>>();
        let roots = selected
            .into_iter()
            .filter(|entry| {
                !has_selected_directory_ancestor(&entry.endpoint, &selected_directories)
            })
            .collect::<Vec<_>>();

        TreeTransferSelectionPlan {
            included_descendants: selected_count.saturating_sub(roots.len()),
            roots,
        }
    }

    /// Using the post-order processing method for trees allows for explicit selection of descendants. This ensures that the parent node is selected after its descendants, while also preventing the deletion range from expanding excessively.
    ///
    /// @author kongweiguang
    pub(super) fn selected_entries_postorder(&self, show_hidden: bool) -> Vec<FileEntry> {
        selected_entries_in_postorder(self.selected_entries(show_hidden))
    }

    /// retrieves the visible items in the current root directory. This is useful when switching between List/Tree modes, as it ensures that only those items that are both visible and actionable are synchronized.
    ///
    /// @author kongweiguang
    pub(super) fn root_entries(&self, show_hidden: bool) -> Vec<FileEntry> {
        let Some(root) = self.root.as_ref() else {
            return Vec::new();
        };
        let Some(TreeDirectoryState::Loaded(entries)) = self.directories.get(root) else {
            return Vec::new();
        };
        sorted_visible_entries(entries, show_hidden)
    }

    /// Check whether the entire endpoint is currently in the batch selection range. For tree-style checkboxes, the display name is not used for inference purposes.
    ///
    /// @author kongweiguang
    pub(super) fn is_selected(&self, endpoint: &FileEndpoint) -> bool {
        self.selected.contains(endpoint)
    }

    /// The application list supports single-choice selection, Ctrl-clicking for switching between options, Shift-clicking for setting range limits, and Ctrl+Shift-clicking for adding new ranges.
    ///
    /// @author kongweiguang
    pub(super) fn apply_selection(
        &mut self,
        endpoint: &FileEndpoint,
        visible: &[FileEndpoint],
        gesture: SelectionGesture,
    ) {
        if !visible.iter().any(|candidate| candidate == endpoint) {
            return;
        }
        match gesture {
            SelectionGesture::Replace => {
                self.selected.clear();
                self.selected.insert(endpoint.clone());
                self.anchor = Some(endpoint.clone());
            }
            SelectionGesture::Toggle => {
                if !self.selected.remove(endpoint) {
                    self.selected.insert(endpoint.clone());
                }
                self.anchor = Some(endpoint.clone());
            }
            SelectionGesture::Extend | SelectionGesture::AddRange => {
                let Some(target) = visible.iter().position(|candidate| candidate == endpoint)
                else {
                    return;
                };
                let anchor = self
                    .anchor
                    .as_ref()
                    .and_then(|anchor| visible.iter().position(|candidate| candidate == anchor))
                    .unwrap_or(target);
                if gesture == SelectionGesture::Extend {
                    self.selected.clear();
                }
                for candidate in &visible[anchor.min(target)..=anchor.max(target)] {
                    self.selected.insert(candidate.clone());
                }
                self.anchor = Some(visible[anchor].clone());
            }
        }
        self.touch();
    }

    /// Select all or clear the currently visible nodes. Subtrees that have not been loaded or are not collapsed will not be included in the operation.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_select_all(&mut self, visible: &[FileEndpoint]) {
        if !visible.is_empty()
            && visible
                .iter()
                .all(|endpoint| self.selected.contains(endpoint))
        {
            self.selected.clear();
            self.anchor = None;
            self.touch();
            return;
        }
        self.selected = visible.iter().cloned().collect();
        self.anchor = visible.first().cloned();
        self.touch();
    }

    /// Select only one real node for synchronization purposes, when opening the editor, setting the keyboard focus, or switching between different modes.
    ///
    /// @author kongweiguang
    pub(super) fn select_only(&mut self, endpoint: &FileEndpoint) {
        self.selected.clear();
        self.selected.insert(endpoint.clone());
        self.anchor = Some(endpoint.clone());
        self.focused = Some(endpoint.clone());
        self.touch();
    }

    /// Synchronizes the complete list of endpoints from the first level. It does not rely on display names, so directories with the same name will not be merged.
    ///
    /// @author kongweiguang
    pub(super) fn select_endpoints(&mut self, endpoints: impl IntoIterator<Item = FileEndpoint>) {
        let endpoints = endpoints.into_iter().collect::<Vec<_>>();
        self.anchor = endpoints.first().cloned();
        self.selected = endpoints.into_iter().collect();
        if self
            .focused
            .as_ref()
            .is_none_or(|focused| !self.selected.contains(focused))
        {
            self.focused = self.anchor.clone();
        }
        self.touch();
    }

    /// After the filtering or refreshing process, any no longer visible options will be cleared. The number of cleared options will be displayed in the UI for clarity.
    ///
    /// @author kongweiguang
    pub(super) fn retain_visible_selection(&mut self, show_hidden: bool) -> usize {
        let visible = self
            .visible_endpoints(show_hidden)
            .into_iter()
            .collect::<HashSet<_>>();
        let before = self.selected.len();
        self.selected.retain(|endpoint| visible.contains(endpoint));
        if self
            .anchor
            .as_ref()
            .is_some_and(|anchor| !visible.contains(anchor))
        {
            self.anchor = None;
        }
        self.touch();
        before.saturating_sub(self.selected.len())
    }

    /// Generate a GPUI TreeItem based on the complete endpoint; all directories contain expandable placeholder lines to trigger lazy loading.
    ///
    /// @author kongweiguang
    pub(super) fn projection(&mut self, show_hidden: bool) -> TreeProjection {
        let root_entries = self
            .root
            .as_ref()
            .and_then(|root| self.directories.get(root))
            .and_then(|state| match state {
                TreeDirectoryState::Loaded(entries) => Some(entries.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let mut nodes = TreeNodeMap::default();
        let mut items = Vec::new();
        for entry in sorted_visible_entries(&root_entries, show_hidden) {
            items.push(self.build_entry_item(entry, show_hidden, &mut nodes));
        }
        nodes.visible_endpoints = self.visible_endpoints(show_hidden);
        let visible = nodes
            .visible_endpoints
            .iter()
            .cloned()
            .collect::<HashSet<_>>();
        nodes.selected = self.selected.intersection(&visible).cloned().collect();
        let focused_id = self
            .focused
            .as_ref()
            .and_then(|focused| self.node_ids.get(&TreeNodeKey::Entry(focused.clone())))
            .cloned();
        self.node_by_id = nodes.nodes.clone();
        TreeProjection {
            items,
            nodes,
            focused_id,
            revision: self.revision,
        }
    }

    /// Cancel all ongoing tree directory reads; the cached results will be retained, allowing for a more precise retry upon the next expansion.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_pending_requests(&mut self) {
        let mut changed = false;
        for state in self.directories.values_mut() {
            if let TreeDirectoryState::Loading { cancellation, .. } = state {
                cancellation.cancel();
                *state = TreeDirectoryState::Unloaded;
                changed = true;
            }
        }
        if changed {
            self.touch();
        }
    }

    /// Map the loading status of tree directories to placeholder lines that are readable by users; failed lines are bound to the parent directory endpoint for explicit retrying.
    ///
    /// @author kongweiguang
    fn build_entry_item(
        &mut self,
        entry: FileEntry,
        show_hidden: bool,
        nodes: &mut TreeNodeMap,
    ) -> TreeItem {
        let endpoint = entry.endpoint.clone();
        let node_id = self.node_id(TreeNodeKey::Entry(endpoint.clone()));
        self.node_by_id
            .insert(node_id.clone(), TreeNode::Entry(endpoint.clone()));
        nodes
            .nodes
            .insert(node_id.clone(), TreeNode::Entry(endpoint.clone()));
        nodes.entries.insert(endpoint.clone(), entry.clone());

        let children = if entry.kind == FileEntryKind::Directory {
            let state = self
                .directories
                .get(&endpoint)
                .cloned()
                .unwrap_or(TreeDirectoryState::Unloaded);
            match state {
                TreeDirectoryState::Loaded(entries) => {
                    let visible = sorted_visible_entries(&entries, show_hidden);
                    if visible.is_empty() {
                        vec![self.placeholder_item(
                            &endpoint,
                            PlaceholderKind::Empty,
                            locale::text("空目录", "Empty directory").to_string(),
                            true,
                            nodes,
                        )]
                    } else {
                        visible
                            .into_iter()
                            .map(|entry| self.build_entry_item(entry, show_hidden, nodes))
                            .collect()
                    }
                }
                TreeDirectoryState::Loading { .. } => vec![self.placeholder_item(
                    &endpoint,
                    PlaceholderKind::Loading,
                    locale::text("正在读取…", "Loading…").to_string(),
                    true,
                    nodes,
                )],
                TreeDirectoryState::Failed(message) => vec![
                    self.placeholder_item(
                        &endpoint,
                        PlaceholderKind::Failed,
                        locale::text(
                            format!("加载失败 · {message} · 点击重试"),
                            format!("Load failed · {message} · click to retry"),
                        )
                        .to_string(),
                        false,
                        nodes,
                    ),
                ],
                TreeDirectoryState::Unloaded => vec![self.placeholder_item(
                    &endpoint,
                    PlaceholderKind::Unloaded,
                    locale::text("展开以读取目录", "Expand to read directory").to_string(),
                    true,
                    nodes,
                )],
            }
        } else {
            Vec::new()
        };

        let accessible_label = if self.selected.contains(&endpoint) {
            locale::text(
                format!("{}，已选择", entry.name),
                format!("{}, selected", entry.name),
            )
            .to_string()
        } else {
            entry.name
        };
        TreeItem::new(node_id, accessible_label)
            .children(children)
            .expanded(self.expanded.contains(&endpoint))
    }

    /// The placeholder node uses a different identity key than the file name, to avoid conflicts between the status line of the same path and the actual file name.
    ///
    /// @author kongweiguang
    fn placeholder_item(
        &mut self,
        directory: &FileEndpoint,
        kind: PlaceholderKind,
        label: String,
        disabled: bool,
        nodes: &mut TreeNodeMap,
    ) -> TreeItem {
        let id = self.node_id(TreeNodeKey::Placeholder {
            directory: directory.clone(),
            kind,
        });
        nodes.nodes.insert(
            id.clone(),
            if kind == PlaceholderKind::Failed {
                TreeNode::Retry(directory.clone())
            } else {
                TreeNode::Placeholder
            },
        );
        TreeItem::new(id, label).disabled(disabled)
    }

    /// Assign stable UI IDs to different nodes in the current projection, ensuring that these IDs are not exposed as paths.
    ///
    /// @author kongweiguang
    fn node_id(&mut self, key: TreeNodeKey) -> String {
        if let Some(id) = self.node_ids.get(&key) {
            return id.clone();
        }
        self.next_node_id = self.next_node_id.wrapping_add(1).max(1);
        let id = format!("file-tree-node-{}", self.next_node_id);
        self.node_ids.insert(key, id.clone());
        id
    }

    /// Collect the order of visible depth-first endpoints. Deduplication of endpoints can prevent recursive loops caused by abnormal provider responses.
    ///
    /// @author kongweiguang
    fn collect_visible(
        &self,
        entries: &[FileEntry],
        show_hidden: bool,
        output: &mut Vec<FileEndpoint>,
        visited: &mut HashSet<FileEndpoint>,
    ) {
        for entry in sorted_visible_entries(entries, show_hidden) {
            if !visited.insert(entry.endpoint.clone()) {
                continue;
            }
            output.push(entry.endpoint.clone());
            if entry.kind != FileEntryKind::Directory || !self.expanded.contains(&entry.endpoint) {
                continue;
            }
            if let Some(TreeDirectoryState::Loaded(children)) =
                self.directories.get(&entry.endpoint)
            {
                self.collect_visible(children, show_hidden, output, visited);
            }
        }
    }

    /// Only ordinary directory nodes are allowed to trigger subsequent requests after the directory is successfully read. Symbolic links always maintain their leaf node semantics.
    ///
    /// @author kongweiguang
    fn is_directory_entry(&self, endpoint: &FileEndpoint) -> bool {
        self.directories.values().any(|state| {
            matches!(state, TreeDirectoryState::Loaded(entries) if entries.iter().any(|entry| {
                &entry.endpoint == endpoint && entry.kind == FileEntryKind::Directory
            }))
        })
    }

    /// After receiving the directory response, the selected items will no longer be visible.
    /// However, the selections within the expanded subtrees that are pending rereading will remain
    /// available. The final clipping will be performed after the corresponding subtrees have been
    /// read either successfully or failed. Subtrees that have not been loaded will still not enter
    /// `selected_entries`.
    ///
    /// @author kongweiguang
    fn prune_selection_preserving_pending_expanded(&mut self, show_hidden: bool) {
        let visible = self
            .visible_endpoints(show_hidden)
            .into_iter()
            .collect::<HashSet<_>>();
        let pending_expanded = self
            .expanded
            .iter()
            .filter(|dir| {
                matches!(
                    self.directories.get(*dir),
                    None | Some(TreeDirectoryState::Unloaded | TreeDirectoryState::Loading { .. })
                )
            })
            .cloned()
            .collect::<Vec<_>>();
        let keep = |endpoint: &FileEndpoint| {
            visible.contains(endpoint)
                || pending_expanded
                    .iter()
                    .any(|dir| is_descendant_endpoint(endpoint, dir))
        };
        self.selected.retain(keep);
        if self.anchor.as_ref().is_some_and(|anchor| !keep(anchor)) {
            self.anchor = None;
        }
        if self.focused.as_ref().is_some_and(|focused| !keep(focused)) {
            self.focused = None;
        }
    }

    /// Clear the cache of the old root node, as well as its node IDs and interaction status. Directory caches are not shared among different endpoints.
    ///
    /// @author kongweiguang
    fn clear_cached_tree(&mut self) {
        self.cancel_pending_requests();
        self.root = None;
        self.directories.clear();
        self.expanded.clear();
        self.selected.clear();
        self.anchor = None;
        self.focused = None;
        self.node_ids.clear();
        self.node_by_id.clear();
    }

    /// Incremental generation, ensuring that the GPUI TreeState only applies the latest projections during the next render.
    ///
    /// @author kongweiguang
    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }
}

/// Uses the same sorting rules as those used for file lists, ensuring that the visible order of items in both tree and list formats is consistent.
///
/// @author kongweiguang
fn sorted_visible_entries(entries: &[FileEntry], show_hidden: bool) -> Vec<FileEntry> {
    let mut visible = entries
        .iter()
        .filter(|entry| show_hidden || !super::render::browser::is_hidden_entry(entry))
        .cloned()
        .collect::<Vec<_>>();
    visible.sort_by(|left, right| {
        super::render::browser::entry_sort_key(left)
            .cmp(&super::render::browser::entry_sort_key(right))
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
    visible
}

/// Determine the descendants of a directory based on the actual parent relationships between endpoints. Do not apply any string prefixes related to POSIX paths.
///
/// @author kongweiguang
pub(super) fn is_descendant_endpoint(candidate: &FileEndpoint, ancestor: &FileEndpoint) -> bool {
    let mut current = candidate.clone();
    while let Some(parent) = super::parent_endpoint(&current) {
        if &parent == ancestor {
            return true;
        }
        if parent == current {
            return false;
        }
        current = parent;
    }
    false
}

/// Search for the selected directory along the parent chain of the entire endpoint. This helps prevent the incorrect merging of paths with the same name or similar prefixes.
///
/// @author kongweiguang
fn has_selected_directory_ancestor(
    candidate: &FileEndpoint,
    selected_directories: &HashSet<FileEndpoint>,
) -> bool {
    let mut current = candidate.clone();
    while let Some(parent) = super::parent_endpoint(&current) {
        if parent == current {
            return false;
        }
        if selected_directories.contains(&parent) {
            return true;
        }
        current = parent;
    }
    false
}

/// Convert the preordered structure of the tree into a stable post-order arrangement. The stack will only retain the current parent directory chain, avoiding the need for full comparisons between pairs of elements.
///
/// @author kongweiguang
fn selected_entries_in_postorder(entries: Vec<FileEntry>) -> Vec<FileEntry> {
    let mut ordered = Vec::with_capacity(entries.len());
    let mut directories = Vec::<FileEntry>::new();

    for entry in entries {
        while directories
            .last()
            .is_some_and(|directory| !is_descendant_endpoint(&entry.endpoint, &directory.endpoint))
        {
            if let Some(directory) = directories.pop() {
                ordered.push(directory);
            }
        }

        if entry.kind == FileEntryKind::Directory {
            directories.push(entry);
        } else {
            ordered.push(entry);
        }
    }

    ordered.extend(directories.into_iter().rev());
    ordered
}

use crate::locale;

#[cfg(test)]
#[path = "../../../tests/unit/files_tree.rs"]
mod tests;

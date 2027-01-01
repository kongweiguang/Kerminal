//! An explicit host boundary for the file context, to avoid misinterpreting file activation as follows through the terminal directory.
//!
//! @author kongweiguang

use gpui_kit::{App, Context, Pixels, Point, base::ScrollbarHandle as _};
use kerminal_core::model::{
    files::{DirectoryListing, FileEndpoint, FileEntry},
    identity::TabId,
};
use kerminal_core::{
    AppError, AppResult,
    platform::external_launch::ExternalTargetLease,
    sessions::UiSessionBinding,
    transfers::{TransferOrigin, TransferQueryScope},
};

use super::{
    BrowserPanel, FileListKeyboardFocus, FileSort, FilesPane, NavigationHistory,
    endpoint_same_filesystem, localized_error,
    selection::FileSelection,
    tree::{FileTreeBrowser, FileTreeContextSnapshot},
    view_mode::{FileEntryFilter, FilesViewMode},
};

/// The absence of terminal binding does not indicate the source of the file; containers always use their own file system identities.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum CompactFilesContext {
    Terminal(UiSessionBinding),
    FileWorkspace(TabId),
    Unavailable,
}

/// Cross-top-level tags only transfer the submitted browsing data, without sharing any information related to entities, scrolling controllers, or ownership of any requests/writes.
#[derive(Clone, Debug)]
pub(crate) struct FileBrowserContextSnapshot {
    endpoint: FileEndpoint,
    listing: DirectoryListing,
    selected: Option<FileEntry>,
    selection: FileSelection,
    keyboard_focus: FileListKeyboardFocus,
    navigation_history: NavigationHistory,
    sort: FileSort,
    entry_filter: FileEntryFilter,
    show_hidden_files: bool,
    scroll_offset: Point<Pixels>,
    tree_context: Option<FileTreeContextSnapshot>,
    tree_scroll_offset: Point<Pixels>,
    /// Only those pure-value baselines that have been observed and submitted will be retained. This helps prevent new entities from mistakenly identifying old successful tasks as new directory changes.
    observed_transfer_rows: Vec<kerminal_core::model::files::TransferSummary>,
}

/// Opening a directory indicates an explicit user intention. The Root role is responsible for deduplicating data in the workspace and managing internal tags.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct OpenDirectoryInWorkspaceRequested {
    pub endpoint: FileEndpoint,
    pub lease: Option<ExternalTargetLease>,
}

/// The projection path is only used after the directory read operation is successful. Failed or delayed requests cannot affect the persistent description of the object.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct FileWorkspaceDirectoryChanged {
    pub endpoint: FileEndpoint,
}

impl FilesPane {
    /// Only lists that have been submitted and are still operable at present will be transferred.
    /// In-transit navigation, tree reading, and writing cannot be disguised as completed snapshots.
    /// Snapshots do not carry terminal capabilities, leases, or cancelation owners. The source
    /// panel still retains full asynchronous lifecycle independence.
    ///
    /// @author kongweiguang
    pub(crate) fn capture_file_browser_context(
        &self,
        cx: &App,
    ) -> Option<FileBrowserContextSnapshot> {
        let panel = &self.panels[1];
        if !self.compact_layout
            || !self.compact_target_is_available()
            || panel.loading
            || panel.requested_endpoint.is_some()
            || panel.directory_error.is_some()
            || panel.failed_directory.is_some()
            || self.file_workspace_directory_close_blocked()
        {
            return None;
        }
        let listing = panel
            .listing
            .as_ref()
            .filter(|listing| listing.directory == panel.endpoint)?;
        let tree_context = if self.view_mode == FilesViewMode::Tree {
            Some(panel.tree.capture_context()?)
        } else {
            None
        };
        let tree_scroll_offset = panel
            .tree_widget
            .as_ref()
            .map(|widget| widget.state.read(cx).scroll_handle().offset())
            .unwrap_or_default();
        Some(FileBrowserContextSnapshot {
            endpoint: panel.endpoint.clone(),
            listing: listing.clone(),
            selected: panel.selected.clone(),
            selection: panel.selection.clone(),
            keyboard_focus: panel.keyboard_focus.clone(),
            navigation_history: panel.navigation_history.clone(),
            sort: panel.sort,
            entry_filter: panel.entry_filter,
            show_hidden_files: self.show_hidden_files,
            scroll_offset: panel.list_scroll.offset(),
            tree_context,
            tree_scroll_offset,
            observed_transfer_rows: self.all_transfer_rows.clone(),
        })
    }

    /// Only the unbound right rail is restored, and the list, selections, and file system
    /// identities are rechecked. The BrowserPanel and scroll controller are recreated, but no
    /// entities are shared; precise targets and leases remain authorized by the next setter step.
    ///
    /// @author kongweiguang
    pub(crate) fn restore_file_browser_context(
        &mut self,
        snapshot: FileBrowserContextSnapshot,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.compact_layout
            || self.current_terminal_endpoint.is_some()
            || self.current_terminal_binding.is_some()
            || self.external_target_lease.is_some()
            || self.panels[1].loading
            || self.panels[1].listing.is_some()
            || self.panels[1].requested_endpoint.is_some()
            || self.panels[1].root_request_cancellation.is_some()
            || self.panels[1].directory_error.is_some()
            || self.panels[1].failed_directory.is_some()
            || self.file_workspace_directory_close_blocked()
            || snapshot.listing.directory != snapshot.endpoint
            || snapshot.navigation_history.current != snapshot.endpoint
            || snapshot
                .listing
                .entries
                .iter()
                .any(|entry| !endpoint_same_filesystem(&entry.endpoint, &snapshot.endpoint))
            || snapshot
                .tree_context
                .as_ref()
                .is_some_and(|tree| !tree.is_for_directory(&snapshot.endpoint))
            || snapshot.selected.as_ref().is_some_and(|selected| {
                !snapshot.listing.entries.contains(selected)
                    && !snapshot
                        .tree_context
                        .as_ref()
                        .is_some_and(|tree| tree.contains_entry(selected))
            })
        {
            return false;
        }
        let tree_mode = snapshot.tree_context.is_some();
        let names = snapshot
            .listing
            .entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect::<Vec<_>>();
        let mut selection = snapshot.selection.clone();
        selection.retain_visible(&names);
        if !tree_mode && selection != snapshot.selection {
            return false;
        }
        let mut panel = BrowserPanel::new(snapshot.endpoint.clone());
        if let Some(tree_context) = snapshot.tree_context {
            panel.tree = FileTreeBrowser::from_context(tree_context, panel.generation);
        }
        panel.set_listing(Some(snapshot.listing));
        panel.selected = snapshot.selected;
        panel.selection = selection;
        panel.keyboard_focus = snapshot.keyboard_focus;
        panel.navigation_history = snapshot.navigation_history;
        panel.sort = snapshot.sort;
        panel.entry_filter = snapshot.entry_filter;
        panel.list_scroll.set_offset(snapshot.scroll_offset);
        self.panels[1] = panel;
        self.active_side = 1;
        self.show_hidden_files = snapshot.show_hidden_files;
        self.view_mode = if tree_mode {
            FilesViewMode::Tree
        } else {
            FilesViewMode::List
        };
        if tree_mode {
            self.ensure_tree_widget(1, cx);
            if let Some(widget) = self.panels[1].tree_widget.as_ref() {
                widget
                    .state
                    .read(cx)
                    .scroll_handle()
                    .set_offset(snapshot.tree_scroll_offset);
            }
        }
        self.all_transfer_rows = snapshot.observed_transfer_rows;
        self.initialized = true;
        self.restored_file_browser_endpoint = Some(snapshot.endpoint);
        self.sync_target_name_requests(cx);
        self.load_bookmarks(1, cx);
        cx.notify();
        true
    }

    /// File activation only updates the host identity; the same file system retains browsing,
    /// selection, scrolling, and ongoing directory requests. Initialization occurs only during the
    /// first binding or across file systems, to avoid repeated reading of parent directories within
    /// the editor.
    ///
    /// @author kongweiguang
    pub(crate) fn set_file_workspace_target(
        &mut self,
        workspace_id: TabId,
        endpoint: FileEndpoint,
        lease: Option<ExternalTargetLease>,
        cx: &mut Context<Self>,
    ) {
        let retained = match self.retain_file_target_lease(&endpoint, lease.as_ref()) {
            Ok(retained) => retained,
            Err(error) => {
                let message = localized_error(&error);
                if !self.compact_target_error_is_current(&message) {
                    self.compact_context = CompactFilesContext::Unavailable;
                    self.current_terminal_endpoint = None;
                    self.current_terminal_binding = None;
                    self.external_target_lease = None;
                    self.invalidate_compact_target(cx);
                    self.status = Some(message);
                    cx.notify();
                }
                return;
            }
        };
        let restored = self.restored_file_browser_endpoint.take();
        // The file workspace does not play the compact right rail entry: When entering this
        // context, it remains in a reserved state waiting for further action. This prevents the
        // preserve branch from generating reads, and ensures that old assets are not consumed
        // during any subsequent normal refresh operations.
        if self.data_entrance.awaiting_result() {
            self.disarm_target_data_entrance(cx);
        }
        let preserve = (self.compact_target_is_available()
            || restored.as_ref() == Some(&self.panels[1].endpoint))
            && endpoint_same_filesystem(&self.panels[1].endpoint, &endpoint);
        let context = CompactFilesContext::FileWorkspace(workspace_id);
        let changed = self.compact_context != context || self.external_target_lease != retained;
        self.compact_context = context;
        self.current_terminal_binding = None;
        self.current_terminal_endpoint = Some(endpoint.clone());
        self.external_target_lease = retained;
        self.terminal_directory_follow_generation = None;
        if !preserve {
            self.invalidate_compact_target(cx);
            self.panels[1].endpoint = endpoint.clone();
            self.panels[1].navigation_history.reset(endpoint.clone());
            self.open_endpoint_on_side(1, endpoint, cx);
        }
        if changed || !preserve {
            cx.notify();
        }
    }

    /// The lease can only be used for the exact host it is assigned to. The target reuse of the
    /// reserved independent scope does not need to be re-applied when it is redrawn. The container
    /// still retains its Container endpoint and will never be rewritten as part of the host root
    /// directory.
    ///
    /// @author kongweiguang
    fn retain_file_target_lease(
        &self,
        endpoint: &FileEndpoint,
        lease: Option<&ExternalTargetLease>,
    ) -> AppResult<Option<ExternalTargetLease>> {
        if let Some(lease) = lease {
            if endpoint.host_id() != Some(lease.host_id()) {
                return Err(AppError::invalid("文件目标与连接租约不匹配"));
            }
            if let Some(current) = self.external_target_lease.as_ref()
                && current.host_id() == lease.host_id()
            {
                return Ok(Some(current.clone()));
            }
            return lease.retain().map(Some);
        }
        Ok(self
            .external_target_lease
            .as_ref()
            .filter(|current| endpoint.host_id() == Some(current.host_id()))
            .cloned())
    }

    /// The host directory page reuses the same FilesPane entity, but only allows a single-column
    /// file layout; duplicate entries remain idempotent. This serves as the boundary between the
    /// file workspace and the dual-end SFTP workstation, and cannot be accidentally maintained by
    /// the caller.
    ///
    /// @author kongweiguang
    pub(crate) fn ensure_host_workspace_layout(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        if !self.file_workspace_layout {
            self.file_workspace_layout = true;
            changed = true;
        }
        if self.compact_layout {
            self.compact_layout = false;
            changed = true;
        }
        if self.active_side != 1 {
            self.active_side = 1;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// Each internal directory is associated with a separate entity owned by the Root. This
    /// configuration eliminates the need for a two-way orchestration framework, and no browsing
    /// state is required. The first item in the list represents the owner of the new task; the
    /// remaining items serve only as historical aliases. An empty collection is also rejected to
    /// prevent tasks having no source.
    ///
    /// @author kongweiguang
    pub(crate) fn configure_file_workspace(
        &mut self,
        endpoint: FileEndpoint,
        lease: Option<ExternalTargetLease>,
        origins: Vec<TransferOrigin>,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        let origin = origins
            .first()
            .cloned()
            .ok_or_else(|| AppError::invalid("文件工作区需要明确的传输来源"))?;
        let retained = self.retain_file_target_lease(&endpoint, lease.as_ref())?;
        let rebind = !self.file_workspace_layout
            || !endpoint_same_filesystem(&self.panels[1].endpoint, &endpoint);
        self.ensure_host_workspace_layout(cx);
        self.host_picker.enabled = false;
        self.active_side = 1;
        self.external_target_lease = retained;
        self.set_transfer_origin(Some(origin), cx);
        self.set_transfer_query_scope(TransferQueryScope::origins(origins), cx);
        if rebind {
            self.invalidate_compact_target(cx);
            self.panels[1].endpoint = endpoint.clone();
            self.panels[1].navigation_history.reset(endpoint.clone());
            if self.initialized {
                self.open_endpoint_on_side(1, endpoint, cx);
            }
        }
        cx.notify();
        Ok(())
    }

    /// The directory entity represents the acknowledgment of submitted write operations and
    /// dialogs. It cannot be removed to simulate a successful cancel operation. Simple reads can be
    /// canceled by Drop; however, writes, transmissions in progress, restores to archiving, and
    /// unresolved confirmations must be completed or explicitly revoked before cancellation is
    /// possible.
    ///
    /// @author kongweiguang
    pub(crate) fn file_workspace_directory_close_blocked(&self) -> bool {
        self.transfer_enqueue_in_progress()
            || self.name_action_busy
            || self.permissions.busy
            || self.delete_action_busy
            || self.name_action.is_some()
            || self.permission_dialog_target.is_some()
            || self.delete_confirmation.is_some()
            || self.pending_transfer_conflict.is_some()
            || self.queue.has_pending_retry()
            || self.queue.has_pending_discard()
            || self.queue.has_pending_recovery_dismissal()
            || self.queue.is_clearing_history()
    }

    /// The Root can read the committed path during saving or subscription processes. It ensures that pending navigations are not mistakenly treated as directories.
    ///
    /// @author kongweiguang
    pub(crate) fn current_directory_endpoint(&self) -> &FileEndpoint {
        &self.panels[1].endpoint
    }

    /// The menu allows for the freezing of explicit directories and independent connection scopes. When the Root node is switched to another source, the request will not be rerouted to other hosts.
    ///
    /// @author kongweiguang
    pub(super) fn request_open_directory_in_workspace(
        &mut self,
        endpoint: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        let lease = match self
            .external_target_lease_for_endpoint(&endpoint)
            .map(|lease| lease.retain())
            .transpose()
        {
            Ok(lease) => lease,
            Err(error) => {
                self.status = Some(localized_error(&error));
                cx.notify();
                return;
            }
        };
        cx.emit(OpenDirectoryInWorkspaceRequested { endpoint, lease });
    }

    /// The query switch only invalidates the generation projection, without navigating directories,
    /// canceling queue preparation, or changing the creation source. The precise source set also
    /// serves as an alias for the “current source”; all views do not overwrite this set. When
    /// switching within the shared transfer station between “all” and “current source”, visual
    /// stability is maintained: switching to all directly reuses the memory global snapshot;
    /// switching to the current source first restores items by clip, and pending authoritative
    /// read-back atomicly replaces the active queue, avoiding the list collapsing and then
    /// expanding again; when rebinding across sources, both caches are immediately cleared to
    /// maintain the isolation boundary between different hosts/tags.
    ///
    /// @author kongweiguang
    pub(crate) fn set_transfer_query_scope(
        &mut self,
        scope: TransferQueryScope,
        cx: &mut Context<Self>,
    ) {
        let scope = match scope {
            TransferQueryScope::Origins(origins) => TransferQueryScope::origins(origins),
            TransferQueryScope::All => TransferQueryScope::All,
        };
        let same_workbench_toggle = self.has_transfer_scope_selector()
            && (matches!(&scope, TransferQueryScope::All) || scope == self.current_source_scope);
        if matches!(scope, TransferQueryScope::Origins(_)) {
            self.current_source_scope = scope.clone();
        }
        if self.transfer_query_scope == scope {
            return;
        }
        self.transfer_query_scope = scope;
        self.transfer_query_generation = self.transfer_query_generation.wrapping_add(1);
        if same_workbench_toggle {
            if matches!(self.transfer_query_scope, TransferQueryScope::All) {
                self.transfer_rows = self.all_transfer_rows.clone();
                self.transfer_rows_stale_for_scope = false;
            } else {
                self.transfer_rows_stale_for_scope = !self.transfer_rows.is_empty();
            }
            let active_scope = self.transfer_query_scope.clone();
            self.transfer_recovery_rows
                .retain(|record| match &active_scope {
                    TransferQueryScope::All => true,
                    TransferQueryScope::Origins(origins) => record
                        .origin
                        .as_ref()
                        .is_some_and(|origin| origins.contains(origin)),
                });
        } else {
            self.transfer_rows.clear();
            self.transfer_rows_stale_for_scope = false;
            self.transfer_recovery_rows.clear();
        }
        if self.initialized {
            self.reload_transfers(cx);
        } else {
            let generation = self.queue.begin_transfer_refresh();
            self.queue.finish_recovery_refresh(generation, Ok(()));
        }
        cx.notify();
    }

    /// Only the shared transfer platform provides a global display option. Independent transfers and the right rail always follow the range specified by the caller.
    ///
    /// @author kongweiguang
    pub(super) fn has_transfer_scope_selector(&self) -> bool {
        !self.compact_layout
            && !self.file_workspace_layout
            && self.transfer_origin == Some(TransferOrigin::SharedWorkbench)
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/files_workspace_context.rs"]
mod tests;

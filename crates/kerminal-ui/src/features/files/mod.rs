//! The local workspace and remote file workspace; the page only manages use cases related to files, bookmarks, and transfers.
//!
//! @author kongweiguang

mod context_menu;
mod dialog;
mod directory_follow;
mod drag_drop;
mod host_key;
mod host_picker;
mod host_tabs;
mod permissions;
mod remote_clipboard;
mod render;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../../../tests/acceptance/features/files/right_rail_acceptance.rs"]
mod right_rail_acceptance;
mod selection;
mod target_names;
mod transfer_queue;
mod transfer_refresh;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../../../tests/acceptance/features/files/transfer_workspace_acceptance.rs"]
mod transfer_workspace_acceptance;
mod tree;
mod view_mode;
mod workspace_context;

pub use host_picker::{CreateSftpHostRequested, FilePaneSide, SftpHostRequested};
#[cfg(feature = "right-rail-acceptance")]
pub use right_rail_acceptance::transfers::{
    RightRailSftpTransferItem, RightRailSftpTransferTarget,
};
pub(crate) use target_names::{FileTargetNameLookup, FileTargetNameState, SftpHostChoice};

use std::{path::PathBuf, time::Instant};

use gpui_kit::{Context, Entity, EventEmitter, Subscription, Window, component::input::InputState};
use kerminal_core::model::files::{
    BookmarkTarget, FileBookmark, FileEndpoint, FileEntry, TransferSummary,
};
use kerminal_core::model::identity::HostId;
use kerminal_core::{
    ApplicationTaskExecutor,
    files::FileService,
    platform::external_launch::ExternalTargetLease,
    preferences::InterfaceDensity,
    sessions::UiSessionBinding,
    transfers::{TransferOrigin, TransferQueryScope, TransferRecoveryRecord, TransferService},
};
pub(crate) use view_mode::FilesViewMode;
use workspace_context::CompactFilesContext;
pub(crate) use workspace_context::FileBrowserContextSnapshot;
pub use workspace_context::{FileWorkspaceDirectoryChanged, OpenDirectoryInWorkspaceRequested};

use crate::features::connections::host_key_dialog::HostKeyIssue;
use crate::locale;
use crate::ui_motion::{TargetDataEntrance, motion_allowed};
use host_key::DirectoryReadAttempt;
#[cfg(test)]
use transfer_refresh::TransferRefreshScope;

/// The file panel prevents the target object from being edited, as well as any independent temporary connections to that object. This ensures that documents remain connected to their original targets, even after switching between terminals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenFileRequested {
    pub endpoint: FileEndpoint,
    pub external_target_lease: Option<ExternalTargetLease>,
}

/// The files in the workspace request the Root to activate the still-existing editor endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActivateEditorFileRequested {
    pub(crate) endpoint: FileEndpoint,
}

/// The file panel only reports changes to endpoints and host selections to the Root node. It does not involve any configuration related to remote shells in the UI.
#[derive(Clone, Debug)]
pub(crate) enum FilesPaneEvent {
    HostKeyChallenge {
        side: FilePaneSide,
        generation: u64,
        endpoint: FileEndpoint,
        issue: HostKeyIssue,
    },
    TransferEndpointsChanged {
        left: FileEndpoint,
        right: Option<FileEndpoint>,
    },
    CancelHostSelection {
        side: FilePaneSide,
        generation: u64,
    },
    ViewModeChanged(FilesViewMode),
}

mod actions;
mod browser_state;
mod directory_ops;
mod endpoints;
mod navigation;
mod transfers_ops;
mod tree_ops;

use browser_state::*;
pub(crate) use endpoints::parent_endpoint;
use endpoints::*;
use transfers_ops::*;

/// The entity representing the sharing status between the local and remote file workspaces; only manages use cases related to files, bookmarks, and transfers.
///
/// @author kongweiguang
pub struct FilesPane {
    files: FileService,
    transfers: TransferService,
    executor: ApplicationTaskExecutor,
    target_name_lookup: FileTargetNameLookup,
    target_names: FileTargetNameState,
    panels: [BrowserPanel; 2],
    directory_navigation_generations: [u64; 2],
    local_directories: [PathBuf; 2],
    locked_left_host_id: Option<HostId>,
    external_target_lease: Option<ExternalTargetLease>,
    active_side: usize,
    follow_terminal_directory: bool,
    current_terminal_endpoint: Option<FileEndpoint>,
    current_terminal_binding: Option<UiSessionBinding>,
    compact_context: CompactFilesContext,
    /// Only the lists transferred through pure browsing snapshots are marked; they will be consumed after the next precise file target is bound.
    restored_file_browser_endpoint: Option<FileEndpoint>,
    /// The central directory page only uses the BrowserPanel on the right side; it does not include the dual-side orchestration framework required for transmission purposes.
    file_workspace_layout: bool,
    /// Only the root read that initiates automatic following is marked; the off switch cannot cancel manual navigation by users.
    terminal_directory_follow_generation: Option<u64>,
    bookmarks: Vec<FileBookmark>,
    bookmarks_target: Option<BookmarkTarget>,
    bookmark_request_target: Option<BookmarkTarget>,
    bookmark_gate: crate::primitives::RequestGate,
    bookmark_error: Option<String>,
    bookmark_error_target: Option<BookmarkTarget>,
    transfer_origin: Option<TransferOrigin>,
    transfer_query_scope: TransferQueryScope,
    /// The read-back and generation actions cannot be canceled; the read-back of the ordinary queue cannot advance to this generation.
    transfer_query_generation: u64,
    current_source_scope: TransferQueryScope,
    all_transfer_rows: Vec<TransferSummary>,
    transfer_rows: Vec<TransferSummary>,
    /// It is set only when switching from “All” to “Current Source” on the same workbench, and before the read-back has been completed. This prevents the incorrect clearing of the button due to old global final-state rows.
    transfer_rows_stale_for_scope: bool,
    transfer_recovery_rows: Vec<TransferRecoveryRecord>,
    queue: transfer_queue::TransferQueueUi,
    host_picker: host_picker::HostPickerState,
    transfer_submission_busy: bool,
    transfer_submission_generation: u64,
    transfer_submission: Option<TransferSubmission>,
    #[cfg(target_os = "windows")]
    drag_out_generation: u64,
    pending_transfer_conflict: Option<PendingTransferConflict>,
    permissions: permissions::PermissionEditor,
    compact_layout: bool,
    /// In the right rail, it indicates whether SFTP is truly visible. When hidden, the frame request is immediately stopped, but the initiated directory reading operations are not canceled.
    active: bool,
    /// Only the compact right rail plays the data once, on the first successful directory result of the new file system/host.
    data_entrance: TargetDataEntrance,
    /// The target endpoint for borrowing armed waiting is read. Only the successful acknowledgment
    /// from that endpoint can be used to borrow the permission. Other operations such as manual
    /// drilling down or regular refreshing cannot borrow or proxy the permission for playback.
    data_entrance_request: Option<FileEndpoint>,
    /// Record the number of times `ready` actually starts and enters the system, so that it can be directly read by telemetry in the running state and for regression verification purposes.
    started_entrances: usize,
    /// Optional system-side motion effect coverage; the reduce_motion function within the application is still determined by the production gate, with a default value of `None`.
    motion_override: Option<bool>,
    view_mode: view_mode::FilesViewMode,
    show_hidden_files: bool,
    status: Option<String>,
    status_details_expanded: bool,
    file_row_height: f32,
    initialized: bool,
    queue_watch_started: bool,
    delete_confirmation: Option<Vec<FileEntry>>,
    delete_action_busy: bool,
    name_input: Option<Entity<InputState>>,
    _name_subscription: Option<Subscription>,
    name_action: Option<NameAction>,
    name_action_side: Option<usize>,
    name_action_target: Option<FileEndpoint>,
    name_action_busy: bool,
    permission_dialog_target: Option<(usize, FileEndpoint)>,
    global_dialog_close_focus: Option<gpui_kit::FocusHandle>,
}

/// The shared short name only indicates the current single file action to be executed. It does not cache or concatenate unreliable paths.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NameAction {
    CreateDirectory,
    Rename,
}

/// The upload selector allows you to limit the system’s selection range based on menu commands.
#[derive(Clone, Copy)]
enum UploadSelectionKind {
    Files,
    Directories,
}

impl FilesPane {
    /// The directory read-only cache can be recreated, but file writes, conflicting operations that need to be confirmed, and unsubmitted names must remain in their original states.
    ///
    /// @author kongweiguang
    pub(crate) fn window_transfer_blocked(&self) -> bool {
        self.transfer_submission_busy
            || self.transfer_submission.is_some()
            || self.pending_transfer_conflict.is_some()
            || self.delete_confirmation.is_some()
            || self.delete_action_busy
            || self.name_action.is_some()
            || self.name_action_busy
            || self.permission_dialog_target.is_some()
            || self.permissions.busy
            || self.queue.has_pending_recovery_dismissal()
            || self.queue.has_pending_retry()
            || self.queue.has_pending_discard()
            || self
                .host_picker
                .target_pending
                .iter()
                .any(|pending| *pending)
    }

    /// The Local endpoint passed in by the generation is the starting point of browsing. Both the
    /// left and right local columns start from this directory, without relying on the process
    /// startup directory. The navigation identity for write operations is independent of the
    /// reading generation. Regular refreshes do not cause the ongoing results to lose their
    /// feedback.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        files: FileService,
        transfers: TransferService,
        executor: ApplicationTaskExecutor,
        target_name_lookup: FileTargetNameLookup,
        endpoint: FileEndpoint,
    ) -> Self {
        let local_directory = match &endpoint {
            FileEndpoint::Local { path } => path.clone(),
            _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };
        let local = FileEndpoint::Local {
            path: local_directory.clone(),
        };
        let target = endpoint;
        Self {
            files,
            transfers,
            executor,
            target_name_lookup,
            target_names: FileTargetNameState::default(),
            panels: [BrowserPanel::new(local), BrowserPanel::new(target)],
            directory_navigation_generations: [0, 0],
            local_directories: [local_directory.clone(), local_directory],
            locked_left_host_id: None,
            external_target_lease: None,
            active_side: 1,
            follow_terminal_directory: false,
            current_terminal_endpoint: None,
            current_terminal_binding: None,
            compact_context: CompactFilesContext::Unavailable,
            restored_file_browser_endpoint: None,
            file_workspace_layout: false,
            terminal_directory_follow_generation: None,
            bookmarks: Vec::new(),
            bookmarks_target: None,
            bookmark_request_target: None,
            bookmark_gate: crate::primitives::RequestGate::new(),
            bookmark_error: None,
            bookmark_error_target: None,
            transfer_origin: Some(TransferOrigin::SharedWorkbench),
            transfer_query_scope: TransferQueryScope::All,
            transfer_query_generation: 0,
            current_source_scope: TransferQueryScope::origins([TransferOrigin::SharedWorkbench]),
            all_transfer_rows: Vec::new(),
            transfer_rows: Vec::new(),
            transfer_rows_stale_for_scope: false,
            transfer_recovery_rows: Vec::new(),
            queue: transfer_queue::TransferQueueUi::default(),
            host_picker: host_picker::HostPickerState::default(),
            transfer_submission_busy: false,
            transfer_submission_generation: 0,
            transfer_submission: None,
            #[cfg(target_os = "windows")]
            drag_out_generation: 0,
            pending_transfer_conflict: None,
            permissions: permissions::PermissionEditor::default(),
            compact_layout: false,
            active: false,
            data_entrance: TargetDataEntrance::default(),
            data_entrance_request: None,
            started_entrances: 0,
            motion_override: None,
            view_mode: view_mode::FilesViewMode::List,
            show_hidden_files: true,
            status: None,
            status_details_expanded: false,
            file_row_height: file_list_row_height(InterfaceDensity::Compact),
            initialized: false,
            queue_watch_started: false,
            delete_confirmation: None,
            delete_action_busy: false,
            name_input: None,
            _name_subscription: None,
            name_action: None,
            name_action_side: None,
            name_action_target: None,
            name_action_busy: false,
            permission_dialog_target: None,
            global_dialog_close_focus: None,
        }
    }

    /// Switch the display according to the actual slots of the host, to avoid misjudging the available space of the right dock using the full window width.
    ///
    /// @author kongweiguang
    pub fn set_compact_layout(&mut self, compact: bool, cx: &mut Context<Self>) {
        if self.compact_layout == compact {
            return;
        }
        self.compact_layout = compact;
        if compact {
            self.set_transfer_origin(None, cx);
        } else {
            self.permission_dialog_target = None;
            // The central workspace does not use local entry; when switching between frames, the waiting time and residual animations are removed to avoid having to re-broadcast after returning to the right rail.
            self.disarm_target_data_entrance(cx);
        }
        if !compact && self.initialized && self.panels[0].listing.is_none() {
            self.load_panel(0, cx);
        }
        cx.notify();
    }

    /// The right rail's visibility only affects the animation lifecycle; it does not initiate,
    /// cancel, or modify any directory reads. When hidden, it remains in its original position, but
    /// any unconsumed targets are retained, allowing the first successful result to be consumed
    /// silently with its original status.
    ///
    /// @author kongweiguang
    pub(crate) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if !active {
            self.data_entrance.settle();
        }
        cx.notify();
    }

    /// By switching the source, all previous projections and unprocessed operations will be immediately canceled. Batches that have already been enqueued will continue to use the identity frozen during submission.
    ///
    /// @author kongweiguang
    pub(crate) fn set_transfer_origin(
        &mut self,
        origin: Option<TransferOrigin>,
        cx: &mut Context<Self>,
    ) {
        if self.transfer_origin == origin {
            return;
        }
        self.cancel_transfer_preparation(cx);
        self.transfer_query_generation = self.transfer_query_generation.wrapping_add(1);
        self.transfer_origin = origin.clone();
        self.current_source_scope = TransferQueryScope::origins(origin);
        self.set_transfer_query_scope(self.current_source_scope.clone(), cx);
    }

    /// Closing the gate only reads the current panel source, preventing the entry status of another pane/tab from being considered as the target source status.
    ///
    /// @author kongweiguang
    pub(crate) fn transfer_origin_matches(&self, origin: &TransferOrigin) -> bool {
        self.transfer_origin.as_ref() == Some(origin)
    }

    /// The density of the global interface is adjusted based on user preferences, ensuring that the step size of the pagination buttons corresponds to the actual number of visible rows.
    ///
    /// @author kongweiguang
    pub(crate) fn set_interface_density(
        &mut self,
        density: InterfaceDensity,
        cx: &mut Context<Self>,
    ) {
        let row_height = file_list_row_height(density);
        if self.file_row_height == row_height {
            return;
        }
        self.file_row_height = row_height;
        cx.notify();
    }

    /// The table header switching function only repaints the list, without rereading the directory content or affecting any transmission tasks.
    ///
    /// @author kongweiguang
    fn toggle_sort(&mut self, side: usize, column: FileSortColumn, cx: &mut Context<Self>) {
        self.panels[side].sort.toggle(column);
        cx.notify();
    }

    /// When switching file type filtering, make sure the clip option is synchronized with the keyboard focus to prevent hidden items from being included in deletion or transfer batches.
    ///
    /// @author kongweiguang
    fn set_file_entry_filter(
        &mut self,
        side: usize,
        filter: view_mode::FileEntryFilter,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.panels.get_mut(side) else {
            return;
        };
        if panel.entry_filter == filter {
            return;
        }
        panel.entry_filter = filter;
        let visible_names = self.visible_names(side);
        let directory = self.panels[side].endpoint.clone();
        self.panels[side].selection.retain_visible(&visible_names);
        self.panels[side]
            .keyboard_focus
            .retain_visible(&directory, &visible_names);
        if self.panels[side]
            .selected
            .as_ref()
            .is_some_and(|selected| !visible_names.iter().any(|name| name == &selected.name))
        {
            self.panels[side].selected = self.selected_entries(side).into_iter().next();
        }
        self.delete_confirmation = None;
        cx.notify();
    }

    /// Terminal sessions are synchronized with trusted directories atomically. File workpaces use
    /// separate entry points, and files are no longer inferred to follow from the absence of a
    /// binding. Switching between terminals on the same host still retains the list of items, and
    /// SSH directories continue to be subject to the original preferences. If the target becomes
    /// invalid, old data will still be revoked. Followings are based on in-transit directories to
    /// avoid slow responses from A→B→A covering the latest locations.
    ///
    /// @author kongweiguang
    ///
    pub(crate) fn set_current_terminal_target(
        &mut self,
        endpoint: Option<FileEndpoint>,
        lease: Option<ExternalTargetLease>,
        binding: Option<UiSessionBinding>,
        cx: &mut Context<Self>,
    ) {
        let endpoint = endpoint.filter(|_| binding.is_some());
        let binding_changed = self.current_terminal_binding != binding;
        let mut action = compact_target_update_action(
            self.current_terminal_endpoint.as_ref(),
            self.panels[1]
                .requested_endpoint
                .as_ref()
                .unwrap_or(&self.panels[1].endpoint),
            endpoint.as_ref(),
            self.follow_terminal_directory,
        );
        if binding_changed
            && self.follow_terminal_directory
            && matches!(endpoint, Some(FileEndpoint::Remote { .. }))
            && action == CompactTargetUpdateAction::Unchanged
        {
            action = CompactTargetUpdateAction::FollowDirectory;
        }
        if action == CompactTargetUpdateAction::Unavailable {
            self.compact_context = CompactFilesContext::Unavailable;
            if self.compact_target_is_cleared() {
                return;
            }
            self.disarm_target_data_entrance(cx);
            self.current_terminal_endpoint = None;
            self.current_terminal_binding = None;
            self.external_target_lease = None;
            self.invalidate_compact_target(cx);
            cx.notify();
            return;
        }
        let Some(endpoint) = endpoint else {
            unreachable!("only a validated local or SSH endpoint can update the compact file rail")
        };
        let retained_lease = match &endpoint {
            FileEndpoint::Remote { host_id, .. } => {
                let current_lease = self
                    .external_target_lease
                    .as_ref()
                    .filter(|current| current.host_id() == host_id);
                match lease.as_ref() {
                    Some(lease) if lease.host_id() == host_id => match current_lease {
                        Some(current) => Some(current.clone()),
                        None => match lease.retain() {
                            Ok(lease) => Some(lease),
                            Err(error) => {
                                let message = localized_error(&error);
                                if !self.compact_target_error_is_current(&message) {
                                    self.current_terminal_endpoint = None;
                                    self.external_target_lease = None;
                                    self.disarm_target_data_entrance(cx);
                                    self.invalidate_compact_target(cx);
                                    self.status = Some(message);
                                    cx.notify();
                                }
                                return;
                            }
                        },
                    },
                    Some(_) => {
                        self.reject_compact_target_lease(cx);
                        return;
                    }
                    None => current_lease.cloned(),
                }
            }
            FileEndpoint::Local { .. } if lease.is_none() => None,
            FileEndpoint::Local { .. } | FileEndpoint::Container { .. } => {
                self.reject_compact_target_lease(cx);
                return;
            }
        };

        let target_changed = self.current_terminal_endpoint.as_ref() != Some(&endpoint);
        let lease_changed = self.external_target_lease != retained_lease;
        if action == CompactTargetUpdateAction::Unchanged
            && !target_changed
            && !lease_changed
            && !binding_changed
        {
            return;
        }

        self.compact_context = binding
            .clone()
            .map(CompactFilesContext::Terminal)
            .unwrap_or(CompactFilesContext::Unavailable);
        self.current_terminal_binding = binding;
        self.current_terminal_endpoint = Some(endpoint.clone());
        self.external_target_lease = retained_lease;

        // The file system is switched to a new target, clearing the old one. The source of the terminal follows the local retention rules and SSH opt-in policies.
        let should_notify = match action {
            CompactTargetUpdateAction::BindTarget => {
                // Only when there is a real file system/host switch does the weapon need to be reloaded once; normal refreshes, following the same host directory, and tree reading do not trigger this process.
                self.begin_target_data_entrance(endpoint.clone(), cx);
                self.invalidate_compact_target(cx);
                self.panels[1].endpoint = endpoint.clone();
                self.panels[1].navigation_history.reset(endpoint.clone());
                self.open_endpoint_on_side(1, endpoint, cx);
                true
            }
            CompactTargetUpdateAction::FollowDirectory => {
                // Switching between split panes within the same SSH host may actually change the
                // directory being accessed. Only when both the binding and the terminal directory
                // change simultaneously will the change be registered as an entry. In the case of
                // the same pane, the cwd follows the previous state to avoid any potential delays
                // in accessing the current directory. When the right rail shows that the same
                // directory (or the same path being read in progress) has been accessed again,
                // rereading the data is unnecessary. The data remains unchanged, and rereading it
                // while making the visible data darker before fading in is simply a meaningless
                // repetition of the request.
                let arm_entrance = binding_changed && target_changed;
                let committed_same_directory = self.panels[1]
                    .listing
                    .as_ref()
                    .is_some_and(|listing| listing.directory == endpoint)
                    && self.panels[1]
                        .requested_endpoint
                        .as_ref()
                        .is_none_or(|pending| pending == &endpoint);
                if !binding_changed || committed_same_directory {
                    self.disarm_target_data_entrance(cx);
                }
                if !committed_same_directory {
                    self.follow_terminal_directory_to(endpoint, arm_entrance, cx);
                }
                // Canceling the qualification when skipping over repeated reads: The cancellation
                // applies only to reads initiated by follow_terminal_directory_to. In this case, an
                // in-progress request may be manually refreshed (load_panel_at has cleared the
                // record), and writing back from scratch could mistakenly cancel user requests that
                // were supposed to be stopped. This violates the principle that “stopping only
                // cancels automatic following.”
                true
            }
            CompactTargetUpdateAction::PreservePath => lease_changed || binding_changed,
            CompactTargetUpdateAction::Unchanged => lease_changed || binding_changed,
            CompactTargetUpdateAction::Unavailable => false,
        };
        if should_notify {
            cx.notify();
        }
    }

    /// The acceptance process only accepts submitted listings for precise directories under already
    /// bound hosts. The navigation is still executed by the regular panel loading chain. Only
    /// errors in reading those directories are considered failures. Independently triggered actions
    /// such as transmission cancellation should not affect the next determination of directory
    /// readiness.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_ready(
        &self,
        host_id: &HostId,
        directory: &str,
    ) -> Result<bool, String> {
        let Some(FileEndpoint::Remote {
            host_id: terminal_host_id,
            ..
        }) = self.current_terminal_endpoint.as_ref()
        else {
            return Ok(false);
        };
        if terminal_host_id != host_id {
            return Err("The active terminal is bound to a different SSH host".to_owned());
        }

        let expected_directory = FileEndpoint::remote(host_id.clone(), directory)
            .map_err(|_| "The fixture SFTP directory path is invalid".to_owned())?;
        if !matches!(
            &expected_directory,
            FileEndpoint::Remote { path, .. } if path.as_str().starts_with('/')
        ) {
            return Err("The fixture SFTP directory path must be absolute".to_owned());
        }

        let panel = &self.panels[1];
        let FileEndpoint::Remote {
            host_id: panel_host_id,
            ..
        } = &panel.endpoint
        else {
            return Err("The SFTP pane is not bound to an SSH endpoint".to_owned());
        };
        if panel_host_id != host_id {
            return Err("The SFTP pane is bound to a different SSH host".to_owned());
        }
        if panel.loading || panel.requested_endpoint.is_some() {
            return Ok(false);
        }
        if let Some(error) = panel.directory_error.as_ref() {
            return Err(error.clone());
        }
        let Some(listing) = panel.listing.as_ref() else {
            return Ok(false);
        };
        let FileEndpoint::Remote {
            host_id: listing_host_id,
            ..
        } = &listing.directory
        else {
            return Err("The current file listing is not an SSH/SFTP listing".to_owned());
        };
        if listing_host_id != host_id {
            return Err("The current file listing belongs to a different SSH host".to_owned());
        }
        Ok(panel.endpoint == expected_directory && listing.directory == expected_directory)
    }

    /// The acceptance process for the explicit directory only uses the standard right-side navigation structure and asynchronous retrieval mechanism. Cross-host or relative path-based access is not allowed.
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_open_directory(
        &mut self,
        host_id: &HostId,
        directory: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(FileEndpoint::Remote {
            host_id: terminal_host_id,
            ..
        }) = self.current_terminal_endpoint.as_ref()
        else {
            return Err("The active terminal is not bound to an SSH host".to_owned());
        };
        if terminal_host_id != host_id {
            return Err("The active terminal is bound to a different SSH host".to_owned());
        }

        let endpoint = FileEndpoint::remote(host_id.clone(), directory)
            .map_err(|_| "The fixture SFTP directory path is invalid".to_owned())?;
        if !matches!(
            &endpoint,
            FileEndpoint::Remote { path, .. } if path.as_str().starts_with('/')
        ) {
            return Err("The fixture SFTP directory path must be absolute".to_owned());
        }
        let FileEndpoint::Remote {
            host_id: panel_host_id,
            ..
        } = &self.panels[1].endpoint
        else {
            return Err("The SFTP pane is not bound to an SSH endpoint".to_owned());
        };
        if panel_host_id != host_id {
            return Err("The SFTP pane is bound to a different SSH host".to_owned());
        }

        let panel = &self.panels[1];
        let needs_navigation = panel.endpoint != endpoint
            || (!panel.loading
                && panel
                    .listing
                    .as_ref()
                    .map(|listing| listing.directory != endpoint)
                    .unwrap_or(true));
        if needs_navigation {
            self.open_endpoint_on_side(1, endpoint, cx);
        }
        Ok(())
    }

    /// Cancel the list and form of the old file system, terminate the root provider, and proceed
    /// with the generation's rejection of late receipts. Names, permissions, and deletion
    /// operations that have been submitted will remain busy until a real receipt is generated;
    /// revoking displays cannot pretend that background operations are completed.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_compact_target(&mut self, cx: &mut Context<Self>) {
        self.restored_file_browser_endpoint = None;
        self.terminal_directory_follow_generation = None;
        self.directory_navigation_generations[1] =
            self.directory_navigation_generations[1].wrapping_add(1);
        let panel = &mut self.panels[1];
        panel.cancel_root_request_cancellation();
        panel.generation = panel.generation.wrapping_add(1);
        panel.loading = false;
        panel.directory_error = None;
        panel.failed_directory = None;
        panel.requested_endpoint = None;
        panel.set_listing(None);
        panel.selected = None;
        panel.selection.clear();
        panel.keyboard_focus.clear();
        panel.pending_selection = None;
        panel.tree.cancel_pending_requests();
        self.bookmark_gate.cancel();
        self.bookmarks.clear();
        self.bookmarks_target = None;
        self.bookmark_request_target = None;
        self.bookmark_error = None;
        self.bookmark_error_target = None;
        self.delete_confirmation = None;
        self.name_action = None;
        self.name_action_side = None;
        self.name_action_target = None;
        self.permission_dialog_target = None;
        self.permissions.reset_selection();
        self.status = None;
        self.cancel_transfer_preparation_for_side(1, cx);
    }

    /// Avoid having the root process repeatedly clean up outdated file targets and advance request generations during each rendering.
    ///
    /// @author kongweiguang
    pub(super) fn compact_target_is_cleared(&self) -> bool {
        let panel = &self.panels[1];
        self.current_terminal_endpoint.is_none()
            && self.external_target_lease.is_none()
            && !panel.loading
            && panel.directory_error.is_none()
            && panel.listing.is_none()
            && panel.selected.is_none()
            && panel.selection == selection::FileSelection::default()
            && panel.pending_selection.is_none()
            && self.bookmarks.is_empty()
            && self.bookmarks_target.is_none()
            && self.bookmark_request_target.is_none()
            && self.bookmark_error.is_none()
            && self.bookmark_error_target.is_none()
            && self.delete_confirmation.is_none()
            && self.name_action.is_none()
            && self.permission_dialog_target.is_none()
            && self.status.is_none()
    }

    /// When the same expired lease agreement is received again, only the first occurrence will be retained. Subsequent requests or notifications for renewal will not be processed again.
    ///
    /// @author kongweiguang
    pub(super) fn compact_target_error_is_current(&self, message: &str) -> bool {
        self.current_terminal_endpoint.is_none()
            && self.external_target_lease.is_none()
            && self.panels[1].listing.is_none()
            && !self.panels[1].loading
            && self.status.as_deref() == Some(message)
    }

    /// When switching to a target identity, the animation effects for each generation should be
    /// advanced together, to avoid the host needing to manage separate gate systems for switching
    /// identities and changing directories in split panes. Only the compact right rail remains
    /// waiting; the central file workspace and other mounts are directly placed in their respective
    /// positions. The target endpoint that is being read during the waiting period cannot be
    /// inferred from the panel state. It must be explicitly provided by the caller; otherwise, the
    /// waiting state will be revoked due to the reading operation itself.
    ///
    /// @author kongweiguang
    pub(super) fn begin_target_data_entrance(
        &mut self,
        armed_target: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        let arm_entrance = self.compact_layout && !self.file_workspace_layout;
        self.data_entrance.target_changed(
            arm_entrance,
            self.data_motion_allowed(cx.reduce_motion()),
            Instant::now(),
        );
        self.data_entrance_request =
            (arm_entrance && self.data_entrance.awaiting_result()).then_some(armed_target);
    }

    /// Avoid entering the waiting state before the target becomes invalid, lease is rejected, or
    /// normal follow-up reading occurs. This prevents delays in successful entry from the old
    /// epoch, as well as subsequent normal refresh operations related to split pane switching. Only
    /// adjust the visual lifecycle; do not touch SFTP leases, directory requests, or already queued
    /// transmissions.
    ///
    /// @author kongweiguang
    pub(super) fn disarm_target_data_entrance(&mut self, cx: &mut Context<Self>) {
        self.data_entrance.target_changed(
            false,
            self.data_motion_allowed(cx.reduce_motion()),
            Instant::now(),
        );
        self.data_entrance_request = None;
    }

    /// If the target remains unchanged, continue to wait in the same generation and migrate to the
    /// newly read generation; any new reads from other endpoints should be immediately canceled.
    /// The decision is based solely on the armed endpoint itself: if the read fails, try reading
    /// failed_directory again. However, if the panel endpoint still remains in the old, already
    /// committed directory, it cannot be used for equivalent comparisons.
    ///
    /// @author kongweiguang
    pub(super) fn track_data_entrance_request(&mut self, endpoint: &FileEndpoint) {
        let continues_armed_request = self.data_entrance.awaiting_result()
            && self.data_entrance_request.as_ref() == Some(endpoint);
        if !continues_armed_request {
            // Cancel the wait and synchronize to clear the playback rights: Manual navigation or
            // heretical refresh cannot be borrowed. Any remaining dead weapons will not be
            // accidentally consumed by unrelated successful results later on.
            self.data_entrance.target_changed(
                false,
                self.data_entrance.allows_motion(),
                Instant::now(),
            );
            self.data_entrance_request = None;
        }
    }

    /// Read the actual number of data entries initiated by the current panel, for use in telemetry and regression verification.
    ///
    /// @author kongweiguang
    pub fn started_entrances(&self) -> usize {
        self.started_entrances
    }

    /// Decide whether to allow the playback of intro animations. The reduce_motion function within the application should always take precedence over any optional system-level overrides.
    ///
    /// @author kongweiguang
    pub(super) fn data_motion_allowed(&self, reduce_motion: bool) -> bool {
        if reduce_motion {
            return false;
        }
        if let Some(allowed) = self.motion_override {
            return allowed;
        }
        motion_allowed(false)
    }

    /// When it is not possible to associate the temporary SSH lease with the current endpoint, the old target can be revoked, while local diagnostics can still be performed.
    ///
    /// @author kongweiguang
    pub(super) fn reject_compact_target_lease(&mut self, cx: &mut Context<Self>) {
        let message = locale::text(
            "当前文件目标与连接租约不匹配。",
            "The file target does not match its connection lease.",
        )
        .to_string();
        if self.compact_target_error_is_current(&message) {
            return;
        }
        self.compact_context = CompactFilesContext::Unavailable;
        self.current_terminal_endpoint = None;
        self.current_terminal_binding = None;
        self.external_target_lease = None;
        self.disarm_target_data_entrance(cx);
        self.invalidate_compact_target(cx);
        self.status = Some(message);
        cx.notify();
    }

    /// The Compact File Bar is only available when the browser still belongs to the Root terminal file system.
    ///
    /// @author kongweiguang
    pub(super) fn compact_target_is_available(&self) -> bool {
        !matches!(self.compact_context, CompactFilesContext::Unavailable)
            && self
                .current_terminal_endpoint
                .as_ref()
                .is_some_and(|current| endpoint_same_filesystem(current, &self.panels[1].endpoint))
    }

    /// The pop-up row menu is only effective for the generation in which it was created, to prevent late clicks when switching hosts and writing to a new target.
    ///
    /// @author kongweiguang
    pub(super) fn browser_action_snapshot_is_current(
        &self,
        side: usize,
        generation: u64,
        endpoint: &FileEndpoint,
    ) -> bool {
        let Some(panel) = self.panels.get(side) else {
            return false;
        };
        panel.generation == generation
            && &panel.endpoint == endpoint
            && (!self.compact_layout || self.compact_target_is_available())
    }

    /// The write-back notification is bound to the navigation identity. Refreshing in the same directory will not render it invalid. If you leave the current path, attempting to return to it again will still result in the rejection of the old notification.
    ///
    /// @author kongweiguang
    pub(super) fn file_action_directory_is_current(
        &self,
        side: usize,
        generation: u64,
        directory: &FileEndpoint,
    ) -> bool {
        self.panels.get(side).is_some_and(|panel| {
            panel.endpoint == *directory
                && self.directory_navigation_generations[side] == generation
                && panel
                    .requested_endpoint
                    .as_ref()
                    .is_none_or(|requested| requested == directory)
        })
    }

    /// Read errors are retained in the directory of the owner. Rendering is derived from the current side. There is no need to guess the source based on the translated text for business feedback.
    ///
    /// @author kongweiguang
    pub(super) fn visible_operation_status(&self) -> Option<&str> {
        if let Some(status) = self.status.as_deref() {
            return Some(status);
        }
        // The list has been displayed using inline error cards. When the same failure occurs, the
        // bottom bar no longer repeats the message. Retries are only shown once. If the list cannot
        // be rendered (due to unbound terminal targets) or if the old list is retained, the bottom
        // bar will still provide a retry option.
        if self.directory_error_is_inline() {
            return None;
        }
        let side = if self.compact_layout {
            1
        } else {
            self.active_side
        };
        self.panels[side].directory_error.as_deref()
    }

    /// Whether the directory error is displayed on the inline cards within the list; this setting remains consistent with the error card determination for `render_browser`.
    ///
    /// @author kongweiguang
    pub(super) fn directory_error_is_inline(&self) -> bool {
        let side = if self.compact_layout {
            1
        } else {
            self.active_side
        };
        let panel = &self.panels[side];
        if panel.directory_error.is_none() || panel.listing.is_some() {
            return false;
        }
        if self.compact_layout {
            self.compact_target_is_available()
        } else {
            !(self.host_picker.enabled && self.host_picker.target_unselected[side])
        }
    }

    /// The new navigation only cancels the display of old forms and receipts on that side. Ongoing tasks will continue to be occupied until the actual receipts are finalized.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_file_action_presentation(&mut self, side: usize) {
        self.directory_navigation_generations[side] =
            self.directory_navigation_generations[side].wrapping_add(1);
        self.status = None;
        self.status_details_expanded = false;
        if self.name_action_side == Some(side) {
            self.name_action = None;
            self.name_action_side = None;
            self.name_action_target = None;
        }
        if self
            .permission_dialog_target
            .as_ref()
            .is_some_and(|(owner, _)| *owner == side)
        {
            self.permission_dialog_target = None;
            self.permissions.reset_selection();
        }
        self.delete_confirmation = None;
    }

    /// When switching languages, only the currently entered text is updated. The actual entities remain unchanged, and any paths or names that the user is working on are not recreated or overwritten.
    ///
    /// @author kongweiguang
    pub fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for panel in &self.panels {
            if let Some(input) = panel.path_input.as_ref() {
                input.update(cx, |state, cx| {
                    state.set_placeholder(
                        locale::text("输入目录路径", "Enter a directory path"),
                        window,
                        cx,
                    )
                });
            }
        }
        if let Some(input) = self.name_input.as_ref() {
            input.update(cx, |state, cx| {
                state.set_placeholder(
                    locale::text("新文件夹名称 / 重命名", "Folder name / rename"),
                    window,
                    cx,
                )
            });
        }
        self.host_picker.refresh_locale(window, cx);
        if let Some(input) = self.permissions.input.as_ref() {
            input.update(cx, |state, cx| {
                state.set_placeholder(
                    locale::text("八进制权限，例如 0755", "Octal mode, e.g. 0755"),
                    window,
                    cx,
                )
            });
        }
        cx.notify();
    }
}

impl EventEmitter<OpenFileRequested> for FilesPane {}
impl EventEmitter<OpenDirectoryInWorkspaceRequested> for FilesPane {}
impl EventEmitter<FileWorkspaceDirectoryChanged> for FilesPane {}
impl EventEmitter<FilesPaneEvent> for FilesPane {}
impl EventEmitter<ActivateEditorFileRequested> for FilesPane {}
impl EventEmitter<SftpHostRequested> for FilesPane {}
impl EventEmitter<CreateSftpHostRequested> for FilesPane {}

#[cfg(test)]
#[path = "../../../tests/unit/files_transfer_completion_refresh.rs"]
mod transfer_completion_refresh_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_initial_remote_binding.rs"]
mod initial_remote_binding_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_transfer_conflicts.rs"]
mod transfer_conflict_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_action_support.rs"]
pub(crate) mod action_test_support;

#[cfg(test)]
#[path = "../../../tests/unit/files_action_regressions.rs"]
mod action_regression_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_transfer_interactions.rs"]
mod transfer_interaction_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_dialog_interactions.rs"]
mod dialog_interaction_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_root_request_cancellation.rs"]
mod root_request_cancellation_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_data_entrance.rs"]
mod data_entrance_tests;

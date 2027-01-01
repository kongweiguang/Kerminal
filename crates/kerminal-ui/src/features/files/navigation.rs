//! File panel navigation, path input, selection, keyboard focus, and cross-bar opening of use cases.
//!
//! @author kongweiguang

use std::path::PathBuf;

use gpui_kit::{
    AppContext as _, Context, Entity, KeyDownEvent, Window,
    component::input::{InputEvent, InputState},
};
use kerminal_application::{
    AppError, AppResult, platform::external_launch::ExternalTargetLease, preferences::ThemeMode,
};
use kerminal_domain::{
    files::{FileEndpoint, FileEntry, FileEntryKind, TransferRequest},
    identity::HostId,
};

use crate::locale;

use super::{
    FileListMovement, FileListNavigation, FilePaneSide, FilesPane, OpenFileRequested,
    PendingSelection, endpoint_matches_locked_host, endpoint_name, endpoint_same_filesystem,
    localized_error, parent_endpoint, render, retain_file_target_lease, selection,
    should_apply_shared_host_local_start, view_mode,
};

impl FilesPane {
    /// The external connection interface switches the file panel to the explicitly specified endpoint, without attempting to infer the current terminal or other hosts involved.
    ///
    /// @author kongweiguang
    pub fn open_endpoint(&mut self, endpoint: FileEndpoint, cx: &mut Context<Self>) {
        let side = if matches!(endpoint, FileEndpoint::Local { .. }) {
            0
        } else {
            1
        };
        self.open_endpoint_on_side(side, endpoint, cx);
    }

    /// The default directory of the host is only used during the initial binding process. When
    /// selecting a host through the shared workspace, this default directory will still be applied,
    /// provided that the initial path remains on the left side. If the same remote host is opened
    /// again, the user’s previous location will be retained, and either the default value or
    /// explicit navigation will take precedence over it. Additionally, re-binding to the same host
    /// will revoke any previously stored information, without releasing any resources occupied by
    /// ongoing requests.
    ///
    /// @author kongweiguang
    pub(crate) fn open_host_endpoint(
        &mut self,
        endpoint: FileEndpoint,
        initial_local_directory: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let apply_shared_local_start = self.initialized
            && should_apply_shared_host_local_start(
                self.host_picker.enabled,
                self.host_picker.target_unselected[1],
                &self.panels[0].endpoint,
                self.panels[0].navigation_history.is_initial(),
                self.locked_left_host_id.is_some(),
            );
        self.cancel_pending_host_selection(FilePaneSide::Right, cx);
        self.host_picker.target_unselected[1] = false;
        self.host_picker.expanded_side = None;
        if (self.initialized || self.panels[1].generation > 0)
            && endpoint_same_filesystem(&self.panels[1].endpoint, &endpoint)
        {
            if !self.initialized {
                self.initialize(cx);
            }
            self.activate_side(1, cx);
            self.reload_transfers(cx);
            return;
        }
        if !self.initialized {
            if let Some(path) = initial_local_directory
                && self.panels[0].generation == 0
                && self.locked_left_host_id.is_none()
            {
                self.invalidate_file_action_presentation(0);
                self.panels[0].endpoint = FileEndpoint::Local { path };
            }
            self.initialized = true;
            self.sync_target_name_requests(cx);
            // The invalid initial directory will be displayed as an error, and the main directory or other locations will not be silently returned.
            self.load_panel(0, cx);
            self.reload_transfers(cx);
        } else if apply_shared_local_start && let Some(path) = initial_local_directory {
            let local_endpoint = FileEndpoint::Local { path };
            if self.panels[0].endpoint != local_endpoint {
                self.invalidate_file_action_presentation(0);
                self.panels[0].endpoint = local_endpoint.clone();
                self.panels[0]
                    .navigation_history
                    .reset(local_endpoint.clone());
                self.panels[0].set_listing(None);
                self.panels[0].selected = None;
                self.panels[0].selection.clear();
                self.panels[0].tree.cancel_pending_requests();
                self.load_panel_at(0, local_endpoint, cx);
            }
        }
        if self.host_picker.enabled {
            self.bind_selected_endpoint(FilePaneSide::Right, endpoint, cx);
        } else {
            self.open_endpoint(endpoint, cx);
        }
    }

    /// Reusing the target bookmark cache when switching between active panels.
    ///
    /// @author kongweiguang
    pub(super) fn activate_side(&mut self, side: usize, cx: &mut Context<Self>) {
        if self.active_side == side {
            return;
        }
        self.active_side = side;
        self.load_bookmarks(side, cx);
        cx.notify();
    }

    /// Place the endpoint in the specified panel. The workspace lock only applies to the left side, and does not affect the copying of targets on the right side.
    ///
    /// @author kongweiguang
    pub(super) fn open_endpoint_on_side(
        &mut self,
        side: usize,
        endpoint: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        self.open_endpoint_on_side_with_selection(side, endpoint, None, cx);
    }

    /// Write the endpoint and the policy to be selected into the panel at once, then initiate directory reading. This prevents the response time from being faster than what is set through the selection process.
    ///
    /// @author kongweiguang
    pub(super) fn open_endpoint_on_side_with_selection(
        &mut self,
        side: usize,
        endpoint: FileEndpoint,
        pending_selection: Option<PendingSelection>,
        cx: &mut Context<Self>,
    ) {
        if self.host_picker.enabled && side < self.panels.len() {
            if self.host_picker.target_pending[side]
                && self.panels[side].endpoint != endpoint
                && let Some(side) = FilePaneSide::from_index(side)
            {
                self.cancel_pending_host_selection(side, cx);
            }
            self.host_picker.target_unselected[side] = false;
            self.host_picker.expanded_side = None;
        }
        if side == 0 && !endpoint_matches_locked_host(&endpoint, self.locked_left_host_id.as_ref())
        {
            self.status = Some(
                locale::text(
                    "目标不属于左侧锁定的主机。",
                    "The target is outside the host locked to the left panel.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.active_side = side;
        self.panels[side].pending_selection = pending_selection;
        self.panels[side].navigation_history.push(endpoint.clone());
        self.delete_confirmation = None;
        self.load_panel_at(side, endpoint, cx);
        cx.notify();
    }

    /// When creating the path input for the first time, only create it initially. Update its value only when the endpoint actually changes. Keep the draft version unchanged until it is submitted for approval.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_path_input(
        &mut self,
        side: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let current_path = render::browser::endpoint_path(&self.panels[side].endpoint);
        if let Some(input) = self.panels[side].path_input.as_ref().cloned() {
            if self.panels[side].path_input_endpoint.as_deref() != Some(current_path.as_str()) {
                self.panels[side].path_input_endpoint = Some(current_path.clone());
                input.update(cx, |state, cx| state.set_value(current_path, window, cx));
            }
            return input;
        }

        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(current_path.clone())
                .placeholder(locale::text("输入目录路径", "Enter a directory path"))
        });
        let subscription = cx.subscribe(&input, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let panel = &mut self.panels[side];
        panel.path_input = Some(input.clone());
        panel.path_input_endpoint = Some(current_path);
        panel._path_subscription = Some(subscription);
        input
    }

    /// Cancel the path draft by using the currently opened directory; no IO operations will be performed, and the current list will not be changed.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_path_edit(
        &mut self,
        side: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current_path = render::browser::endpoint_path(&self.panels[side].endpoint);
        if let Some(input) = self.panels[side].path_input.as_ref() {
            input.update(cx, |state, cx| {
                state.set_value(current_path.clone(), window, cx)
            });
        }
        self.panels[side].path_input_endpoint = Some(current_path);
        self.status = None;
        cx.notify();
    }

    /// The “Enter” and “Jump” buttons use the same submission path. If the keyboard combination is not released, the draft text and directory will be retained, preventing the submission of unconfirmed content.
    ///
    /// @author kongweiguang
    pub(super) fn commit_path_edit(&mut self, side: usize, cx: &mut Context<Self>) {
        let Some(input) = self.panels[side].path_input.as_ref().cloned() else {
            return;
        };
        if input.read(cx).is_composing() {
            return;
        }
        let draft = input.update(cx, |state, _| state.value().to_string());
        let endpoint = match render::browser::endpoint_for_path(&self.panels[side].endpoint, &draft)
        {
            Ok(endpoint) => endpoint,
            Err(error) => {
                self.status = Some(localized_error(&error));
                cx.notify();
                return;
            }
        };
        if side == 0 && !endpoint_matches_locked_host(&endpoint, self.locked_left_host_id.as_ref())
        {
            self.status = Some(
                locale::text(
                    "目标不属于左侧锁定的主机。",
                    "The target is outside the host locked to the left panel.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }

        self.active_side = side;
        self.panels[side].pending_selection = None;
        self.panels[side].selected = None;
        self.panels[side].selection.clear();
        self.delete_confirmation = None;
        self.status = None;
        self.panels[side].navigation_history.push(endpoint.clone());
        self.load_panel_at(side, endpoint, cx);
        cx.notify();
    }

    /// Hidden files are also clipped and become invisible. The results are expressed in rows and counts, with no additional prompts for selected clips.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_hidden_files(&mut self, cx: &mut Context<Self>) {
        self.show_hidden_files = !self.show_hidden_files;
        for panel in &mut self.panels {
            panel.tree.retain_visible_selection(self.show_hidden_files);
        }
        if !self.show_hidden_files {
            for side in 0..self.panels.len() {
                let visible_names = self.visible_names(side);
                self.panels[side].selection.retain_visible(&visible_names);
                let hidden_selection = self.panels[side]
                    .selected
                    .as_ref()
                    .is_some_and(render::browser::is_hidden_entry);
                if hidden_selection {
                    self.panels[side].selected = None;
                }
            }
        }
        cx.notify();
    }

    /// The returned names are sorted according to the currently visible and ordered directories. The selection of ranges, filtering, and rendering all follow the same order.
    ///
    /// @author kongweiguang
    pub(super) fn visible_names(&self, side: usize) -> Vec<String> {
        let Some(listing) = self.panels[side].listing.as_ref() else {
            return Vec::new();
        };
        let entry_filter = self.panels[side].entry_filter;
        let mut entries = listing
            .entries
            .iter()
            .filter(|entry| {
                (self.show_hidden_files || !render::browser::is_hidden_entry(entry))
                    && entry_filter.matches(entry.kind)
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            render::browser::compare_entries(left, right, self.panels[side].sort)
        });
        entries
            .into_iter()
            .map(|entry| entry.name.clone())
            .collect()
    }

    /// From the current list, select multiple options that still exist and meet the current type filtering criteria. The single selection from the old recovery entry will remain compatible with the fallback option.
    ///
    /// @author kongweiguang
    pub(super) fn selected_entries(&self, side: usize) -> Vec<FileEntry> {
        let panel = &self.panels[side];
        if self.view_mode == view_mode::FilesViewMode::Tree {
            return panel.tree.selected_entries(self.show_hidden_files);
        }
        let Some(listing) = panel.listing.as_ref() else {
            return panel.selected.clone().into_iter().collect();
        };
        let mut entries = listing
            .entries
            .iter()
            .filter(|entry| {
                (self.show_hidden_files || !render::browser::is_hidden_entry(entry))
                    && panel.entry_filter.matches(entry.kind)
                    && panel.selection.contains(&entry.name)
            })
            .cloned()
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| render::browser::compare_entries(left, right, panel.sort));
        entries
    }

    /// Update the selected identity and bind it to a stable account. When switching sides, bookmarks on that side will also be loaded simultaneously.
    ///
    /// @author kongweiguang
    pub(super) fn select_entry(
        &mut self,
        side: usize,
        entry: FileEntry,
        gesture: selection::SelectionGesture,
        ordered_names: &[String],
        cx: &mut Context<Self>,
    ) {
        if side == 0
            && !endpoint_matches_locked_host(&entry.endpoint, self.locked_left_host_id.as_ref())
        {
            self.status = Some(
                locale::text(
                    "文件项不属于左侧锁定的主机。",
                    "The file entry is outside the host locked to the left panel.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        if self.active_side != side {
            self.active_side = side;
            self.load_bookmarks(side, cx);
        }
        self.delete_confirmation = None;
        let directory = self.panels[side].endpoint.clone();
        self.panels[side]
            .keyboard_focus
            .set_active(&directory, &entry.name, ordered_names);
        self.panels[side]
            .selection
            .apply(&entry.name, ordered_names, gesture);
        let focused_entry = if self.panels[side].selection.contains(&entry.name) {
            Some(entry)
        } else {
            self.panels[side]
                .listing
                .as_ref()
                .and_then(|listing| {
                    let entry_filter = self.panels[side].entry_filter;
                    listing.entries.iter().find(|candidate| {
                        self.panels[side].selection.contains(&candidate.name)
                            && (self.show_hidden_files
                                || !render::browser::is_hidden_entry(candidate))
                            && entry_filter.matches(candidate.kind)
                    })
                })
                .cloned()
        };
        self.panels[side].selected = focused_entry;
        cx.notify();
    }

    /// The mouse cursor does not retain its independent focus. After clicking, the cursor returns to the list owner, allowing the arrow keys to be used to navigate across virtual rows smoothly.
    ///
    /// @author kongweiguang
    pub(super) fn focus_browser_list(
        &self,
        side: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(handle) = self
            .panels
            .get(side)
            .and_then(|panel| panel.list_focus_handle.as_ref())
        {
            window.focus(handle, cx);
        }
    }

    /// After verifying the target position, move the cursor to the current viewport, and scroll directly to the active row. The height of the row is determined based on the frame in which the event was triggered, afin to avoid misalignment when text scales during navigation.
    ///
    /// @author kongweiguang
    pub(super) fn move_list_keyboard_focus(
        &mut self,
        navigation: FileListNavigation<'_>,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        let FileListNavigation {
            side,
            generation,
            directory,
            ordered_names,
            row_height,
        } = navigation;
        let movement = match event.keystroke.key.to_ascii_lowercase().as_str() {
            "up" => FileListMovement::Previous,
            "down" => FileListMovement::Next,
            "pageup" => FileListMovement::PagePrevious {
                visible_rows: self.panels.get(side).map_or(0, |panel| {
                    (f32::from(panel.list_scroll.bounds().size.height) / row_height).floor()
                        as usize
                }),
            },
            "pagedown" => FileListMovement::PageNext {
                visible_rows: self.panels.get(side).map_or(0, |panel| {
                    (f32::from(panel.list_scroll.bounds().size.height) / row_height).floor()
                        as usize
                }),
            },
            "home" => FileListMovement::First,
            "end" => FileListMovement::Last,
            _ => return,
        };
        if !self.browser_action_snapshot_is_current(side, generation, directory) {
            return;
        }
        let Some(panel) = self.panels.get_mut(side) else {
            return;
        };
        if panel.loading {
            return;
        }
        let Some(listing) = panel
            .listing
            .as_ref()
            .filter(|listing| &listing.directory == directory)
        else {
            return;
        };
        let Some(index) = panel
            .keyboard_focus
            .move_active(directory, ordered_names, movement)
        else {
            return;
        };
        let Some(name) = ordered_names.get(index) else {
            return;
        };
        let Some(entry) = listing
            .entries
            .iter()
            .find(|entry| &entry.name == name)
            .cloned()
        else {
            return;
        };
        let scroll = panel.list_scroll.clone();

        self.select_entry(
            side,
            entry,
            if event.keystroke.modifiers.shift {
                selection::SelectionGesture::Extend
            } else {
                selection::SelectionGesture::Replace
            },
            ordered_names,
            cx,
        );
        scroll.scroll_to_item(index, gpui_kit::ScrollStrategy::Nearest);
    }

    /// Keyboard operations only read the visible items of the current generation, avoiding the need to reclaim rows or handle outdated directory entries due to delayed events.
    ///
    /// @author kongweiguang
    pub(super) fn keyboard_active_entry(
        &self,
        side: usize,
        generation: u64,
        directory: &FileEndpoint,
        ordered_names: &[String],
    ) -> Option<FileEntry> {
        if !self.browser_action_snapshot_is_current(side, generation, directory) {
            return None;
        }
        let panel = self.panels.get(side)?;
        if panel.loading {
            return None;
        }
        let listing = panel
            .listing
            .as_ref()
            .filter(|listing| &listing.directory == directory)?;
        let active_name = panel.keyboard_focus.active_name(directory, ordered_names)?;
        listing
            .entries
            .iter()
            .find(|entry| entry.name.as_str() == active_name)
            .cloned()
    }

    /// Select all or clear the entries in the Active Directory list. The “Select All” option applies only to the rows that are visible after filtering.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_select_all(&mut self, side: usize, cx: &mut Context<Self>) {
        self.activate_side(side, cx);
        if self.view_mode == view_mode::FilesViewMode::Tree {
            let visible = self.panels[side]
                .tree
                .visible_endpoints(self.show_hidden_files);
            if visible.is_empty() {
                self.status = Some(
                    locale::text(
                        "当前树视图没有已加载且可见的项目。",
                        "There are no loaded visible items in the tree.",
                    )
                    .to_string(),
                );
                cx.notify();
                return;
            }
            self.panels[side].tree.toggle_select_all(&visible);
            let selected = self.panels[side]
                .tree
                .selected_entries(self.show_hidden_files);
            self.panels[side].selected = selected.first().cloned();
            self.delete_confirmation = None;
            cx.notify();
            return;
        }
        let visible_names = self.visible_names(side);
        if visible_names.is_empty() {
            self.status = Some(
                locale::text(
                    "当前目录没有可选择的项目。",
                    "There are no visible items to select.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let all_selected = visible_names
            .iter()
            .all(|name| self.panels[side].selection.contains(name));
        if all_selected {
            self.panels[side].selection.clear();
            self.panels[side].selected = None;
        } else {
            self.panels[side].selection.select_all(&visible_names);
            if let Some(entry) = self.panels[side]
                .listing
                .as_ref()
                .and_then(|listing| {
                    let entry_filter = self.panels[side].entry_filter;
                    listing.entries.iter().find(|entry| {
                        self.panels[side].selection.contains(&entry.name)
                            && (self.show_hidden_files || !render::browser::is_hidden_entry(entry))
                            && entry_filter.matches(entry.kind)
                    })
                })
                .cloned()
            {
                self.panels[side].selected = Some(entry);
            }
        }
        cx.notify();
    }

    /// Entering and double-clicking to open the gate allows the temporary target to obtain an
    /// independent lease before leaving the source panel. In a tree-based mode, only the
    /// endpoint-level tree selection is updated; sub-directory file names are not written to the
    /// root list `selection`, to avoid errors in passing tree snapshots across tags.
    ///
    /// @author kongweiguang
    pub(super) fn open_entry(&mut self, side: usize, entry: FileEntry, cx: &mut Context<Self>) {
        if entry.kind == FileEntryKind::Directory {
            self.activate_entry(side, entry, cx);
            return;
        }
        if entry.kind != FileEntryKind::File {
            self.status = Some(
                locale::text(
                    "只有普通文件可以在编辑器中打开。",
                    "Only regular files can be opened in the editor.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.activate_side(side, cx);
        if self.view_mode == view_mode::FilesViewMode::Tree {
            self.panels[side].tree.select_only(&entry.endpoint);
        } else {
            self.panels[side].selection.select_only(
                endpoint_name(&entry.endpoint)
                    .as_deref()
                    .unwrap_or(entry.name.as_str()),
            );
        }
        self.panels[side].selected = Some(entry.clone());
        self.request_open_file(entry.endpoint, cx);
        cx.notify();
    }

    /// All file entries use the same lease checking mechanism. If the target becomes invalid, the original panel will remain displayed, along with an error message. The current host will not be changed accordingly.
    ///
    /// @author kongweiguang
    pub(super) fn request_open_file(&mut self, endpoint: FileEndpoint, cx: &mut Context<Self>) {
        let external_target_lease =
            match retain_file_target_lease(&endpoint, self.external_target_lease.as_ref()) {
                Ok(lease) => lease,
                Err(error) => {
                    self.status = Some(
                        locale::text(
                            error.public_message(),
                            "The temporary connection is unavailable; the file cannot be opened.",
                        )
                        .to_string(),
                    );
                    cx.notify();
                    return;
                }
            };
        cx.emit(OpenFileRequested {
            endpoint,
            external_target_lease,
        });
    }

    /// Open the parent directory of the transfer target. Make sure the target is not already published; only select it if it actually exists.
    ///
    /// @author kongweiguang
    pub(super) fn locate_transfer_destination(
        &mut self,
        destination: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        let Some(parent) = parent_endpoint(&destination) else {
            self.status = Some(
                locale::text(
                    "目标路径没有可显示的父目录。",
                    "The destination has no parent directory to display.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let side = if endpoint_same_filesystem(&self.panels[0].endpoint, &destination) {
            0
        } else if endpoint_same_filesystem(&self.panels[1].endpoint, &destination) {
            1
        } else if matches!(parent, FileEndpoint::Local { .. }) {
            0
        } else {
            1
        };
        let selection = endpoint_name(&destination).map(PendingSelection::IfPresent);
        self.open_endpoint_on_side_with_selection(side, parent, selection, cx);
    }

    /// Restore an independent dual-panel transfer workspace, and verify that the locked host on the
    /// left side matches the initial selection. Both rebindings require the navigation identity to
    /// be changed. Any old writes should only be cleaned up, without interfering with the restored
    /// workspace.
    ///
    /// @author kongweiguang
    pub fn open_workspace_transfer(
        &mut self,
        left: FileEndpoint,
        right: Option<FileEndpoint>,
        locked_left_host_id: Option<HostId>,
        initial_right_selection: Option<String>,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        if !endpoint_matches_locked_host(&left, locked_left_host_id.as_ref()) {
            return Err(AppError::invalid("左侧文件 endpoint 与锁定主机不匹配"));
        }

        self.initialized = true;
        self.host_picker.target_unselected = [false, right.is_none()];
        self.host_picker.targets_initialized = true;
        self.host_picker.restored_targets = true;
        self.host_picker.expanded_side = None;
        self.locked_left_host_id = None;
        if let FileEndpoint::Local { path } = &left {
            self.local_directories[0] = path.clone();
        }
        if let Some(FileEndpoint::Local { path }) = &right {
            self.local_directories[1] = path.clone();
        }
        self.host_picker.last_emitted_endpoints = Some((left.clone(), right.clone()));
        let right_endpoint = right.unwrap_or_else(|| FileEndpoint::Local {
            path: self.local_directories[1].clone(),
        });
        self.invalidate_file_action_presentation(0);
        self.invalidate_file_action_presentation(1);
        self.panels[0].endpoint = left;
        let left_endpoint = self.panels[0].endpoint.clone();
        self.panels[0].navigation_history.reset(left_endpoint);
        self.panels[0].pending_selection = None;
        self.panels[0].selected = None;
        self.panels[0].selection.clear();
        self.panels[1].endpoint = right_endpoint;
        let right_endpoint = self.panels[1].endpoint.clone();
        self.panels[1].navigation_history.reset(right_endpoint);
        self.panels[1].pending_selection = initial_right_selection.map(PendingSelection::Required);
        self.panels[1].selected = None;
        self.panels[1].selection.clear();
        self.sync_target_name_requests(cx);
        self.bookmarks.clear();
        self.bookmarks_target = None;
        self.bookmark_request_target = None;
        self.bookmark_error = None;
        self.bookmark_error_target = None;
        self.bookmark_gate.cancel();
        self.status = None;
        self.delete_confirmation = None;
        self.name_action = None;
        self.active_side = 1;
        self.external_target_lease = None;
        self.load_panel(0, cx);
        if !self.host_picker.target_unselected[1] {
            self.load_panel(1, cx);
        }
        self.reload_transfers(cx);
        cx.notify();
        Ok(())
    }

    /// Atomic reception of Root transfer for one-time SFTP targets: Verification is successful, and the current panel is modified only after retention is completed.
    ///
    /// @author kongweiguang
    pub fn open_external_endpoint(
        &mut self,
        endpoint: FileEndpoint,
        lease: &ExternalTargetLease,
        cx: &mut Context<Self>,
    ) -> AppResult<()> {
        let FileEndpoint::Remote { host_id, .. } = &endpoint else {
            return Err(AppError::invalid(
                "临时外部文件目标必须是 SSH/SFTP endpoint",
            ));
        };
        if host_id != lease.host_id() {
            return Err(AppError::invalid("临时连接 lease 与文件 endpoint 不匹配"));
        }

        let retained = match self.external_target_lease.as_ref() {
            Some(current) if current.host_id() == host_id => current.clone(),
            _ => lease.retain()?,
        };
        self.external_target_lease = Some(retained);
        self.open_endpoint(endpoint, cx);
        Ok(())
    }

    /// When the Root component is confirmed to have been closed in the external workspace, the pane scope is released. Any ongoing I/O operations related to cloning will continue to run for a while longer.
    ///
    /// @author kongweiguang
    pub fn release_external_target(&mut self, host_id: &HostId) -> bool {
        if self
            .external_target_lease
            .as_ref()
            .is_some_and(|lease| lease.host_id() == host_id)
        {
            self.external_target_lease = None;
            true
        } else {
            false
        }
    }

    /// Root view synchronization preferences; the page is rendered using the current semantic color scheme defined by the Kit.
    pub fn set_theme_mode(&mut self, _mode: ThemeMode, cx: &mut Context<Self>) {
        cx.notify();
    }

    /// I/O operations are initiated only during the first rendering process. A persistent focus owner is created for both the left and right lists, preventing repeated allocation of resources due to frequent reallocation of virtual rows.
    ///
    /// @author kongweiguang
    pub(super) fn initialize(&mut self, cx: &mut Context<Self>) {
        for panel in &mut self.panels {
            if panel.list_focus_handle.is_none() {
                panel.list_focus_handle = Some(cx.focus_handle().tab_stop(true));
            }
        }
        if self.initialized {
            return;
        }
        self.initialized = true;
        self.sync_target_name_requests(cx);
        if !self.compact_layout && !self.file_workspace_layout {
            self.load_panel(0, cx);
        }
        if (!self.host_picker.enabled || !self.host_picker.target_unselected[1])
            && (!self.compact_layout || self.compact_target_is_available())
            && !self.panels[1].loading
            && self.panels[1].listing.is_none()
            && self.panels[1].failed_directory.is_none()
        {
            self.load_panel(1, cx);
        }
        self.reload_transfers(cx);
    }

    /// Manually refreshing the data while checking the left and right directories and the unified transmission queue. If no remote device is selected, the local directory on the left side will not be read again.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_workbench(&mut self, cx: &mut Context<Self>) {
        for side in 0..2 {
            if !self.host_picker.enabled || !self.host_picker.target_unselected[side] {
                self.refresh_panel(side, cx);
            }
        }
        self.reload_transfers(cx);
    }

    /// Borrow the pane scope for the current remote file use case; the asynchronous operation holds the clone until the IO is cleaned up.
    ///
    /// @author kongweiguang
    pub(super) fn external_target_lease_for_endpoint(
        &self,
        endpoint: &FileEndpoint,
    ) -> Option<ExternalTargetLease> {
        let lease = self.external_target_lease.as_ref()?;
        (endpoint.host_id() == Some(lease.host_id())).then(|| lease.clone())
    }

    /// The lease is only transmitted when the transmission endpoint actually references the current temporary HostId. Saving the host information still occurs through the regular queue mechanism.
    ///
    /// @author kongweiguang
    pub(super) fn external_target_lease_for_request(
        &self,
        request: &TransferRequest,
    ) -> Option<ExternalTargetLease> {
        let lease = self.external_target_lease.as_ref()?;
        [&request.source, &request.destination]
            .into_iter()
            .any(|endpoint| endpoint.host_id() == Some(lease.host_id()))
            .then(|| lease.clone())
    }
}

//! Use cases for file directory reading, synchronization of host target names, bookmark reading and writing, and activation of parent directories/items.
//!
//! @author kongweiguang

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use gpui_kit::{Context, base::VirtualListScrollHandle};
use kerminal_core::AppResult;
use kerminal_core::model::files::{FileBookmark, FileEndpoint, FileEntry, FileEntryKind};

use crate::locale;

use super::{
    DirectoryReadAttempt, FilePaneSide, FileWorkspaceDirectoryChanged, FilesPane, PendingSelection,
    begin_panel_load_request, bookmark_response_is_current, bookmark_target,
    endpoint_matches_locked_host, endpoint_name, finish_panel_load_request, localized_error,
    parent_endpoint, render, view_mode,
};

impl FilesPane {
    /// Directory reading is handled by the supervised executor. The “generation” mechanism ensures that slow responses do not overwrite the paths that users have just switched to.
    ///
    /// @author kongweiguang
    pub(super) fn load_panel(&mut self, side: usize, cx: &mut Context<Self>) {
        let endpoint = self.panels[side].endpoint.clone();
        self.load_panel_at(side, endpoint, cx);
    }

    /// Retrying with the exact endpoint used in the previous failed request still fails. Even if the old list is retained, the system cannot silently return to the original directory.
    ///
    /// @author kongweiguang
    pub(super) fn retry_panel_load(&mut self, side: usize, cx: &mut Context<Self>) {
        let endpoint = self.panels[side]
            .failed_directory
            .clone()
            .unwrap_or_else(|| self.panels[side].endpoint.clone());
        self.load_panel_at(side, endpoint, cx);
    }

    /// Cancel the old root provider and remove the original directory form; refresh the same
    /// directory while retaining scrolling, selection, and independent operation feedback. Only the
    /// errors from previous reads will be cleared upon retry; options that are pending should be
    /// categorized by source, with those that need to be restored and those that have not yet been
    /// published should be transferred.
    ///
    /// @author kongweiguang
    pub(super) fn load_panel_at(
        &mut self,
        side: usize,
        endpoint: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        self.read_panel_directory(side, endpoint, DirectoryReadAttempt::Initial, cx);
    }

    /// Retain the endpoint requested by the user until the handshake confirmation is completed. The automatic continuation will still be handled through the normal cleanup process.
    pub(super) fn read_panel_directory(
        &mut self,
        side: usize,
        endpoint: FileEndpoint,
        attempt: DirectoryReadAttempt,
        cx: &mut Context<Self>,
    ) {
        self.panels[side].host_key_endpoint = None;
        if side == 1 {
            self.terminal_directory_follow_generation = None;
        }
        let previous_intent = self.panels[side]
            .requested_endpoint
            .as_ref()
            .or(self.panels[side].failed_directory.as_ref())
            .unwrap_or(&self.panels[side].endpoint);
        let changing_directory = previous_intent != &endpoint;
        if changing_directory {
            self.invalidate_file_action_presentation(side);
        }
        self.cancel_transfer_preparation_for_side(side, cx);
        self.panels[side]
            .keyboard_focus
            .reset_for_directory(&endpoint);
        if self.panels[side].endpoint != endpoint {
            self.panels[side].list_scroll = VirtualListScrollHandle::new();
        }
        let (generation, cancellation) = {
            let panel = &mut self.panels[side];
            panel.directory_error = None;
            panel.failed_directory = None;
            let generation = begin_panel_load_request(
                &mut panel.generation,
                &mut panel.loading,
                &mut panel.requested_endpoint,
                &endpoint,
            );
            let cancellation = panel.begin_root_request_cancellation(generation);
            (generation, cancellation)
        };
        let requested_endpoint = endpoint.clone();
        // The identity registration for target reading is only shown in the right rail: The reading
        // from the central console on the left side has nothing to do with the right rail's armed
        // status. The armed status remains pending until this reading is completed, and other
        // endpoints' manual navigation or refreshes will be immediately canceled.
        if side == 1 {
            self.track_data_entrance_request(&endpoint);
        }
        self.panels[side]
            .tree
            .begin_root_request(&endpoint, generation);
        let external_target_lease = self.external_target_lease_for_endpoint(&endpoint);
        let entrance_epoch = self.data_entrance.epoch();
        let files = self.files.clone();
        let executor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |cancel| async move {
                    let _external_target_scope = external_target_lease;
                    files.list_directory(cancel, endpoint).await
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    let locked_left_host_id = pane.locked_left_host_id.clone();
                    let panel = &mut pane.panels[side];
                    panel.finish_root_request_cancellation(generation);
                    if !finish_panel_load_request(
                        panel.generation,
                        generation,
                        &mut panel.requested_endpoint,
                        &requested_endpoint,
                    ) {
                        return;
                    }
                    if side == 1 && pane.terminal_directory_follow_generation == Some(generation) {
                        pane.terminal_directory_follow_generation = None;
                    }
                    panel.loading = false;
                    panel.directory_error = None;
                    panel.failed_directory = None;
                    let mut entrance_succeeded = false;
                    match result {
                        Ok(listing) => {
                            if side == 0
                                && !endpoint_matches_locked_host(
                                    &listing.directory,
                                    locked_left_host_id.as_ref(),
                                )
                            {
                                pane.panels[side].set_listing(None);
                                pane.status = Some(
                                    locale::text(
                                        "文件服务返回了锁定主机以外的路径。",
                                        "The file service returned a path outside the locked host.",
                                    )
                                    .to_string(),
                                );
                                cx.notify();
                                return;
                            }
                            let show_hidden_files = pane.show_hidden_files;
                            pane.panels[side].tree.set_root_listing(
                                listing.directory.clone(),
                                generation,
                                listing.entries.clone(),
                                show_hidden_files,
                            );
                            let mut visible_entries = listing
                                .entries
                                .iter()
                                .filter(|entry| {
                                    show_hidden_files || !render::browser::is_hidden_entry(entry)
                                })
                                .collect::<Vec<_>>();
                            visible_entries.sort_by(|left, right| {
                                render::browser::entry_sort_key(left)
                                    .cmp(&render::browser::entry_sort_key(right))
                                    .then_with(|| {
                                        left.name.to_lowercase().cmp(&right.name.to_lowercase())
                                    })
                            });
                            let keyboard_visible_names = visible_entries
                                .iter()
                                .filter(|entry| pane.panels[side].entry_filter.matches(entry.kind))
                                .map(|entry| entry.name.clone())
                                .collect::<Vec<_>>();
                            let panel = &mut pane.panels[side];
                            if panel.endpoint != listing.directory {
                                panel.selection.clear();
                                panel.selected = None;
                                panel.pending_tree_selection = None;
                            }
                            panel.endpoint = listing.directory.clone();
                            let requested_selection = panel.pending_selection.take();
                            let selected = if let Some(selection) = requested_selection.as_ref() {
                                let name = match selection {
                                    PendingSelection::Required(name)
                                    | PendingSelection::IfPresent(name) => name,
                                };
                                listing
                                    .entries
                                    .iter()
                                    .find(|entry| &entry.name == name)
                                    .cloned()
                            } else {
                                panel.selected.as_ref().and_then(|previous| {
                                    listing
                                        .entries
                                        .iter()
                                        .find(|entry| entry.endpoint == previous.endpoint)
                                        .cloned()
                                        .or_else(|| {
                                            (pane.view_mode == view_mode::FilesViewMode::Tree
                                                && panel.tree.is_selected(&previous.endpoint))
                                            .then(|| previous.clone())
                                        })
                                })
                            };
                            if requested_selection.is_some() {
                                panel.selection.clear();
                                if let Some(entry) = selected.as_ref() {
                                    panel.selection.select_only(&entry.name);
                                }
                            }
                            panel.selection.retain_visible(&keyboard_visible_names);
                            panel
                                .keyboard_focus
                                .retain_visible(&listing.directory, &keyboard_visible_names);
                            if matches!(requested_selection, Some(PendingSelection::Required(_)))
                                && selected.is_none()
                            {
                                pane.status = Some(
                                    locale::text(
                                        "恢复的选择项当前不可用。",
                                        "The restored selection is no longer available.",
                                    )
                                    .to_string(),
                                );
                            }
                            panel.selected = selected;
                            panel.set_listing(Some(listing));
                            entrance_succeeded = true;
                            if let FileEndpoint::Local { path } = &panel.endpoint {
                                pane.local_directories[side] = path.clone();
                            }
                            if pane.file_workspace_layout && side == 1 {
                                cx.emit(FileWorkspaceDirectoryChanged {
                                    endpoint: pane.panels[1].endpoint.clone(),
                                });
                            }
                            pane.complete_active_host_tab_refresh(side);
                            pane.load_expanded_tree_directories(side, cx);
                            if side == pane.active_side {
                                pane.load_bookmarks(side, cx);
                            }
                        }
                        Err(error) => {
                            let (message, issue) = attempt.failure(&requested_endpoint, &error);
                            panel.directory_error = Some(message);
                            panel.failed_directory = Some(requested_endpoint.clone());
                            panel.pending_selection = None;
                            if let Some(issue) = issue {
                                pane.emit_host_key_challenge(
                                    side,
                                    generation,
                                    requested_endpoint.clone(),
                                    issue,
                                    cx,
                                );
                            }
                        }
                    }
                    if entrance_succeeded && side == 1 && pane.compact_layout {
                        // For each successful execution of side-1, it is necessary to achieve a
                        // success in the “ready” phase first. In this case, the initial baseline is
                        // registered using the “ready” branch; otherwise, any subsequent target
                        // switching will never involve armed status. The animation only plays
                        // during the time when the target reaches its first success in the “armed”
                        // phase. Manual downgrades or refreshes do not count as successful target
                        // switches, even if the endpoints are the same.
                        let consume_entrance = !pane.file_workspace_layout
                            && pane.data_entrance.awaiting_result()
                            && pane.data_entrance_request.as_ref() == Some(&requested_endpoint);
                        let animate = consume_entrance
                            && pane.active
                            && pane.data_entrance.allows_motion()
                            && pane.data_motion_allowed(cx.reduce_motion());
                        let entrance_started =
                            pane.data_entrance
                                .ready(entrance_epoch, Instant::now(), animate);
                        // The playback qualification requires a one-time payment. Whether the animation is actually initiated or not, the waiting period will still begin.
                        if consume_entrance {
                            pane.data_entrance_request = None;
                        }
                        if entrance_started {
                            pane.started_entrances = pane.started_entrances.saturating_add(1);
                        }
                    }
                    pane.sync_target_name_requests(cx);
                    pane.emit_transfer_endpoints_changed(cx);
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Synchronize the target list for both panels; the same HostId or container identity can only be queried once.
    ///
    /// @author kongweiguang
    pub(super) fn sync_target_name_requests(&mut self, cx: &mut Context<Self>) {
        let endpoints = self
            .panels
            .iter()
            .map(|panel| panel.endpoint.clone())
            .collect::<Vec<_>>();
        let requests = self
            .target_names
            .synchronize(endpoints, &self.target_name_lookup);
        for request in requests {
            let lookup = self.target_name_lookup.clone();
            let executor = self.executor.clone();
            let key = request.key;
            let query_key = key.clone();
            let generation = request.generation;
            cx.spawn(async move |this, cx| {
                let result = executor
                    .run_cancellable(
                        request.cancellation,
                        move |operation_cancellation| async move {
                            lookup.resolve(query_key, operation_cancellation).await
                        },
                    )
                    .await;
                cx.update(|app| {
                    let _ = this.update(app, |pane, cx| {
                        if pane.target_names.complete(&key, generation, result) {
                            cx.notify();
                        }
                    });
                });
            })
            .detach();
        }
    }

    /// The bookmarks of the current active endpoint are cached based on the target identity; both generation and target verification prevent the rejection of outdated responses that have been delayed.
    ///
    /// @author kongweiguang
    pub(super) fn load_bookmarks(&mut self, side: usize, cx: &mut Context<Self>) {
        if side != self.active_side {
            return;
        }
        let endpoint = self.panels[side].endpoint.clone();
        let Some((target, _)) = bookmark_target(&endpoint) else {
            self.bookmark_gate.cancel();
            self.bookmark_request_target = None;
            self.bookmark_error = None;
            self.bookmark_error_target = None;
            return;
        };
        if self.bookmarks_target.as_ref() == Some(&target) {
            if self.bookmark_request_target.is_some() {
                self.bookmark_gate.cancel();
                self.bookmark_request_target = None;
            }
            self.bookmark_error = None;
            self.bookmark_error_target = None;
            return;
        }
        if self.bookmark_request_target.as_ref() == Some(&target) {
            return;
        }
        let ticket = self.bookmark_gate.begin();
        let generation = ticket.generation();
        self.bookmark_request_target = Some(target.clone());
        self.bookmark_error = None;
        self.bookmark_error_target = None;
        let external_target_lease = self.external_target_lease_for_endpoint(&endpoint);
        let files = self.files.clone();
        let executor = self.executor.clone();
        let requested_target = target.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(ticket.clone_token(), move |cancel| async move {
                    let _external_target_scope = external_target_lease;
                    files.list_bookmarks(cancel, requested_target).await
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    if !pane.bookmark_gate.matches(generation)
                        || pane.bookmark_request_target.as_ref() != Some(&target)
                    {
                        return;
                    }
                    pane.bookmark_request_target = None;
                    pane.apply_bookmark_result(generation, target, pane.active_side, result, cx);
                });
            });
        })
        .detach();
    }

    /// Enter the directory item. For ordinary files, an explicit editing interface should still be
    /// provided. First, cancel the old form’s ability to be displayed. Then, submit the directory
    /// entry to prevent any late writes from overwriting the new entries.
    ///
    /// @author kongweiguang
    pub(super) fn activate_entry(&mut self, side: usize, entry: FileEntry, cx: &mut Context<Self>) {
        self.delete_confirmation = None;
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
        let switched_side = self.active_side != side;
        self.active_side = side;
        if entry.kind == FileEntryKind::Directory {
            self.invalidate_file_action_presentation(side);
            self.panels[side]
                .navigation_history
                .push(entry.endpoint.clone());
            self.panels[side].endpoint = entry.endpoint;
            self.panels[side].pending_selection = None;
            self.panels[side].selected = None;
            self.panels[side].selection.clear();
            self.load_panel(side, cx);
            return;
        }
        if switched_side {
            self.load_bookmarks(side, cx);
        }
        if let Some(name) = endpoint_name(&entry.endpoint) {
            self.panels[side].selection.select_only(&name);
        }
        self.panels[side].selected = Some(entry);
        cx.notify();
    }

    /// Returns the parent path of the current directory. POSIX remote paths are not subject to
    /// Windows path validation rules. Parent directory navigation and address bar jumps share the
    /// same constraints regarding write-back notifications. This ensures that navigation actions
    /// are not missed due to pre-written endpoints.
    ///
    /// @author kongweiguang
    pub(super) fn navigate_parent(&mut self, side: usize, cx: &mut Context<Self>) {
        let Some(endpoint) = parent_endpoint(&self.panels[side].endpoint) else {
            return;
        };
        if self.host_picker.target_pending[side]
            && let Some(side) = FilePaneSide::from_index(side)
        {
            self.cancel_pending_host_selection(side, cx);
        }
        if side == 0 && !endpoint_matches_locked_host(&endpoint, self.locked_left_host_id.as_ref())
        {
            self.status = Some(
                locale::text(
                    "父目录不属于左侧锁定的主机。",
                    "The parent directory is outside the host locked to the left panel.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        self.panels[side].navigation_history.push(endpoint.clone());
        self.invalidate_file_action_presentation(side);
        self.panels[side].endpoint = endpoint;
        self.panels[side].pending_selection = None;
        self.panels[side].selected = None;
        self.panels[side].selection.clear();
        self.load_panel(side, cx);
        self.emit_transfer_endpoints_changed(cx);
    }

    /// Adds or removes the current path of the specified panel as a bookmark in the target folder. The validation is performed based on the endpoints of the panel. The active side can be switched without losing any results.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_bookmark(&mut self, side: usize, cx: &mut Context<Self>) {
        let endpoint = self.panels[side].endpoint.clone();
        let Some((target, path)) = bookmark_target(&endpoint) else {
            self.status = Some(
                locale::text(
                    "当前路径无法安全表示为书签。",
                    "This path cannot be safely bookmarked.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        };
        let bookmarked = self
            .bookmarks
            .iter()
            .any(|bookmark| bookmark.target == target && bookmark.path == path);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_millis()).ok())
            .unwrap_or_default();
        let bookmark = FileBookmark {
            created_at_unix_ms: timestamp,
            target: target.clone(),
            path,
            label: None,
        };
        self.write_bookmark(side, bookmark, !bookmarked, cx);
    }

    /// Re-validates the target identity before removing a bookmark captured in the menu so a stale menu cannot alter another host's favorites.
    ///
    /// @author kongweiguang
    pub(super) fn remove_bookmark(
        &mut self,
        side: usize,
        bookmark: FileBookmark,
        cx: &mut Context<Self>,
    ) {
        self.write_bookmark(side, bookmark, false, cx);
    }

    /// Bookmarks are written with respect to “target” and “generation”. This ensures that duplicate entries are avoided, and any invalid returns from older hosts are rejected.
    ///
    /// @author kongweiguang
    pub(super) fn write_bookmark(
        &mut self,
        side: usize,
        bookmark: FileBookmark,
        bookmarked: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(endpoint) = self.panels.get(side).map(|panel| panel.endpoint.clone()) else {
            return;
        };
        let Some((target, _)) = bookmark_target(&endpoint) else {
            return;
        };
        if bookmark.target != target {
            self.status = Some(
                locale::text(
                    "书签属于另一个文件目标，未作修改。",
                    "The bookmark belongs to another file target and was not changed.",
                )
                .to_string(),
            );
            cx.notify();
            return;
        }
        let external_target_lease = self.external_target_lease_for_endpoint(&endpoint);
        let ticket = self.bookmark_gate.begin();
        let generation = ticket.generation();
        self.bookmark_request_target = None;
        self.bookmark_error = None;
        self.bookmark_error_target = None;
        if self.bookmarks_target.as_ref() == Some(&target) {
            self.bookmarks_target = None;
        }
        let files = self.files.clone();
        let executor = self.executor.clone();
        let request_target = target.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(ticket.clone_token(), move |cancel| async move {
                    let _external_target_scope = external_target_lease;
                    files.set_bookmark(cancel, bookmark, bookmarked).await
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    pane.apply_bookmark_result(generation, request_target, side, result, cx);
                });
            });
        })
        .detach();
    }

    /// Unify the submission of receipts for both reading and writing of bookmarks: Only when the generation and the current panel target match will the cache and error messages be updated.
    ///
    /// @author kongweiguang
    pub(super) fn apply_bookmark_result(
        &mut self,
        generation: u64,
        target: kerminal_core::model::files::BookmarkTarget,
        side: usize,
        result: AppResult<Vec<FileBookmark>>,
        cx: &mut Context<Self>,
    ) {
        let Some(current_endpoint) = self.panels.get(side).map(|panel| &panel.endpoint) else {
            return;
        };
        if !bookmark_response_is_current(
            generation,
            self.bookmark_gate.generation(),
            &target,
            current_endpoint,
        ) {
            return;
        }
        match result {
            Ok(bookmarks) => {
                self.bookmarks = bookmarks;
                self.bookmarks_target = Some(target);
                self.bookmark_error = None;
                self.bookmark_error_target = None;
            }
            Err(error) => {
                let message = localized_error(&error);
                self.bookmark_error = Some(message.clone());
                self.bookmark_error_target = Some(target);
                self.status = Some(message);
            }
        }
        cx.notify();
    }
}

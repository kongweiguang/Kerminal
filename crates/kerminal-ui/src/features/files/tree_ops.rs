//! Switch between the inert directory tree mode in the file panel, bind controls to events, and read asynchronous subdirectories.
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, Context, Entity, Window,
    component::tree::{TreeEvent, TreeState},
};
use kerminal_core::model::files::FileEndpoint;

use crate::locale;

use super::{
    DirectoryReadAttempt, FilesPane, FilesPaneEvent, FilesViewMode, endpoint_matches_locked_host,
    parent_endpoint, render, selection, tree, view_mode,
};

impl FilesPane {
    /// Switching between the list and the lazy tree only syncs the visible selections, without
    /// triggering any additional IO or clipping notifications. The count is directly reflected in
    /// the results. When returning to the tree mode, if there are expanded subdirectories that have
    /// not been refreshed yet, incremental reading will be initiated as needed, and the Root memory
    /// preferences will be notified accordingly.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_tree_view(&mut self, cx: &mut Context<Self>) {
        let side = self.active_side;
        if self.view_mode == view_mode::FilesViewMode::List {
            let entry_filter = self.panels[side].entry_filter;
            let endpoints = self.panels[side]
                .listing
                .as_ref()
                .map(|listing| {
                    listing
                        .entries
                        .iter()
                        .filter(|entry| {
                            self.panels[side].selection.contains(&entry.name)
                                && (self.show_hidden_files
                                    || !render::browser::is_hidden_entry(entry))
                                && entry_filter.matches(entry.kind)
                        })
                        .map(|entry| entry.endpoint.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            self.panels[side].tree.select_endpoints(endpoints);
            self.view_mode = view_mode::FilesViewMode::Tree;
            self.load_expanded_tree_directories(side, cx);
        } else {
            let root = self.panels[side].endpoint.clone();
            let entry_filter = self.panels[side].entry_filter;
            let selected = self.panels[side]
                .tree
                .selected_entries(self.show_hidden_files);
            let root_selected = selected
                .iter()
                .filter(|entry| {
                    parent_endpoint(&entry.endpoint).as_ref() == Some(&root)
                        && entry_filter.matches(entry.kind)
                })
                .cloned()
                .collect::<Vec<_>>();
            let selected_names = root_selected
                .iter()
                .map(|entry| entry.name.clone())
                .collect::<Vec<_>>();
            self.panels[side].selection.clear();
            self.panels[side].selection.select_all(&selected_names);
            self.panels[side].selected = root_selected.first().cloned();
            self.view_mode = view_mode::FilesViewMode::List;
        }
        self.delete_confirmation = None;
        cx.emit(FilesPaneEvent::ViewModeChanged(self.view_mode));
        cx.notify();
    }

    /// Returns the file view mode used by the current panel. This mode is utilized for Root’s cross-tag memory and inheritance capabilities.
    ///
    /// @author kongweiguang
    pub(crate) fn view_mode(&self) -> FilesViewMode {
        self.view_mode
    }

    /// Map view menu items to the switching between lists and lazy trees functionality.
    ///
    /// @author kongweiguang
    pub(crate) fn set_file_view_mode(&mut self, target: FilesViewMode, cx: &mut Context<Self>) {
        if self.view_mode != target {
            self.toggle_tree_view(cx);
        }
    }

    /// The Kit status is updated only when the tree is displayed for the first time, or when there are changes to the model version. This ensures that the virtual list and keyboard focus remain intact during these processes.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_tree_widget(&mut self, side: usize, cx: &mut Context<Self>) {
        if self.panels[side].tree_widget.is_none() {
            let projection = self.panels[side].tree.projection(self.show_hidden_files);
            let state = cx.new(|cx| TreeState::new(cx).items(projection.items));
            self.panels[side].tree_widget = Some(tree::TreeWidget::new(side, state, cx));
        }

        let projection = self.panels[side].tree.projection(self.show_hidden_files);
        let Some(widget) = self.panels[side].tree_widget.as_mut() else {
            return;
        };
        if widget.projected_revision == projection.revision {
            return;
        }

        widget.node_map = projection.nodes;
        widget.projected_revision = projection.revision;
        let state = widget.state.clone();
        let focused_id = projection.focused_id.map(gpui_kit::SharedString::from);
        state.update(cx, |state, cx| {
            state.set_items(projection.items, cx);
            let selected_index = focused_id.as_ref().and_then(|id| state.index_of(id));
            if selected_index.is_some() {
                state.set_selected_index(selected_index, cx);
            }
        });
    }

    /// The events related to expanding and collapsing the GPUI tree are handled at the endpoint level. Only one level of subdirectories is requested during expansion.
    ///
    /// @author kongweiguang
    pub(super) fn handle_tree_event(
        &mut self,
        side: usize,
        _state: Entity<TreeState>,
        event: TreeEvent,
        cx: &mut Context<Self>,
    ) {
        if self.panels[side].loading {
            return;
        }
        let node_id = match &event {
            TreeEvent::Expanded(id) | TreeEvent::Collapsed(id) => id.as_ref(),
        };
        let node = self.panels[side]
            .tree_widget
            .as_ref()
            .and_then(|widget| widget.node_map.nodes.get(node_id))
            .cloned();
        let Some(tree::TreeNode::Entry(endpoint)) = node else {
            return;
        };

        match event {
            TreeEvent::Expanded(_) => {
                self.panels[side].tree.expand(&endpoint);
                self.load_tree_directory(side, endpoint, cx);
            }
            TreeEvent::Collapsed(_) => {
                self.panels[side].tree.collapse(&endpoint);
                if self.panels[side]
                    .host_key_endpoint
                    .as_ref()
                    .is_some_and(|pending| {
                        pending == &endpoint || tree::is_descendant_endpoint(pending, &endpoint)
                    })
                {
                    self.panels[side].host_key_endpoint = None;
                }
                if let Some(entry) = self.panels[side].tree.entry(&endpoint)
                    && self.panels[side].selected.as_ref().is_some_and(|selected| {
                        parent_endpoint(&selected.endpoint).as_ref() == Some(&endpoint)
                            || tree::is_descendant_endpoint(&selected.endpoint, &endpoint)
                    })
                {
                    self.panels[side].selected = Some(entry);
                }
            }
        }
        cx.notify();
    }

    /// The focus row in GPUI only supports single-item selection; batch selections are still managed by a complete set of endpoints.
    ///
    /// @author kongweiguang
    pub(super) fn handle_tree_focus_changed(
        &mut self,
        side: usize,
        state: Entity<TreeState>,
        cx: &mut Context<Self>,
    ) {
        let Some(node_id) = state
            .read(cx)
            .selected_item()
            .map(|item| item.id.to_string())
        else {
            return;
        };
        let node = self.panels[side]
            .tree_widget
            .as_ref()
            .and_then(|widget| widget.node_map.nodes.get(&node_id))
            .cloned();
        let Some(tree::TreeNode::Entry(endpoint)) = node else {
            return;
        };
        let Some(entry) = self.panels[side].tree.entry(&endpoint) else {
            return;
        };
        if side == 0 && !endpoint_matches_locked_host(&endpoint, self.locked_left_host_id.as_ref())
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
        self.panels[side].tree.set_focused(Some(endpoint.clone()));
        if self.active_side != side {
            self.activate_side(side, cx);
        }
        if self.panels[side]
            .selected
            .as_ref()
            .is_some_and(|selected| selected.endpoint == endpoint)
        {
            return;
        }
        self.panels[side].selected = Some(entry.clone());
        cx.notify();
    }

    /// Only the individual expanded subdirectories under the tree view are refreshed. The entire tree remains expanded, preventing any reloading of the root directory.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_tree_directory(
        &mut self,
        side: usize,
        directory: FileEndpoint,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.view_mode != view_mode::FilesViewMode::Tree
            || self.panels[side].endpoint == directory
            || self.panels[side].loading
        {
            return false;
        }
        if !self.panels[side]
            .tree
            .invalidate_directory_for_refresh(&directory)
        {
            return false;
        }
        self.load_tree_directory(side, directory, cx);
        true
    }

    /// After the root directory or parent directory is refreshed, incremental reloading of directly sub-directories that are still expanded and not yet loaded is performed as needed.
    ///
    /// @author kongweiguang
    pub(super) fn load_expanded_tree_directories_under(
        &mut self,
        side: usize,
        parent: &FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        if self.view_mode != view_mode::FilesViewMode::Tree || self.panels[side].loading {
            return;
        }
        let children = self.panels[side].tree.expanded_unloaded_children(parent);
        for child in children {
            self.load_tree_directory(side, child, cx);
        }
    }

    /// After the loading of the root directory is completed, the first level of subdirectories will be read again in an incremental manner. Once each subdirectory is processed, the process continues to restore deeper levels of directories.
    ///
    /// @author kongweiguang
    pub(super) fn load_expanded_tree_directories(&mut self, side: usize, cx: &mut Context<Self>) {
        let root = self.panels[side].endpoint.clone();
        self.load_expanded_tree_directories_under(side, &root, cx);
    }

    /// The reading of sub-directories is supervised by the executor. Token, complete endpoint, panel generation, and request ID must all match simultaneously.
    ///
    /// @author kongweiguang
    pub(super) fn load_tree_directory(
        &mut self,
        side: usize,
        endpoint: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        self.read_tree_directory(side, endpoint, DirectoryReadAttempt::Initial, cx);
    }

    /// Tree nodes only deliver the handshake challenge when the acknowledgment can still be completed without affecting the original request. They will automatically retry until they reach the maximum number of attempts allowed.
    pub(super) fn read_tree_directory(
        &mut self,
        side: usize,
        endpoint: FileEndpoint,
        attempt: DirectoryReadAttempt,
        cx: &mut Context<Self>,
    ) {
        if self.panels[side].loading {
            return;
        }
        let generation = self.panels[side].generation;
        let Some((request_id, cancellation)) = self.panels[side]
            .tree
            .begin_directory_request(&endpoint, generation)
        else {
            cx.notify();
            return;
        };
        let external_target_lease = self.external_target_lease_for_endpoint(&endpoint);
        let files = self.files.clone();
        let executor = self.executor.clone();
        if self.panels[side].host_key_endpoint.as_ref() == Some(&endpoint) {
            self.panels[side].host_key_endpoint = None;
        }
        let request_endpoint = endpoint.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |cancel| async move {
                    cancellation.bind_task_token(cancel.clone());
                    let _external_target_scope = external_target_lease;
                    files.list_directory(cancel, request_endpoint).await
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    if pane.panels[side].generation != generation {
                        return;
                    }
                    if side == 0
                        && result.as_ref().is_ok_and(|listing| {
                            listing.entries.iter().any(|entry| {
                                !endpoint_matches_locked_host(
                                    &entry.endpoint,
                                    pane.locked_left_host_id.as_ref(),
                                )
                            })
                        })
                    {
                        let _ = pane.panels[side].tree.complete_directory_request(
                            &endpoint,
                            generation,
                            request_id,
                            pane.show_hidden_files,
                            Err(locale::text(
                                "子目录包含锁定主机之外的路径",
                                "The directory contains a path outside the locked host",
                            )
                            .to_string()),
                        );
                        cx.notify();
                        return;
                    }
                    let mut issue = None;
                    let result = result.map_err(|error| {
                        let (message, challenge) = attempt.failure(&endpoint, &error);
                        issue = challenge;
                        message
                    });
                    let completed = pane.panels[side].tree.complete_directory_request(
                        &endpoint,
                        generation,
                        request_id,
                        pane.show_hidden_files,
                        result,
                    );
                    if completed {
                        if let Some(pending) = pane.panels[side]
                            .pending_tree_selection
                            .as_ref()
                            .filter(|target| parent_endpoint(target).as_ref() == Some(&endpoint))
                            .cloned()
                        {
                            pane.panels[side].pending_tree_selection = None;
                            if let Some(updated) = pane.panels[side].tree.entry(&pending) {
                                pane.panels[side].tree.select_only(&pending);
                                pane.panels[side].selected = Some(updated);
                            } else {
                                pane.status = Some(
                                    locale::text(
                                        "恢复的选择项当前不可用。",
                                        "The restored selection is no longer available.",
                                    )
                                    .to_string(),
                                );
                            }
                        } else if let Some(selected_endpoint) = pane.panels[side]
                            .selected
                            .as_ref()
                            .filter(|entry| {
                                parent_endpoint(&entry.endpoint).as_ref() == Some(&endpoint)
                            })
                            .map(|entry| entry.endpoint.clone())
                        {
                            pane.panels[side].selected =
                                pane.panels[side].tree.entry(&selected_endpoint);
                        } else if pane.view_mode == view_mode::FilesViewMode::Tree
                            && pane.panels[side].selected.is_none()
                        {
                            pane.panels[side].selected = pane.panels[side]
                                .tree
                                .selected_entries(pane.show_hidden_files)
                                .into_iter()
                                .next();
                        }
                        if let Some(issue) = issue {
                            pane.emit_host_key_challenge(
                                side,
                                generation,
                                endpoint.clone(),
                                issue,
                                cx,
                            );
                        } else {
                            pane.load_expanded_tree_directories_under(side, &endpoint, cx);
                        }
                        cx.notify();
                    }
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// The tree selection is only used by this module and its render sub-modules. It does not expose the types of internal selection gestures to other features.
    ///
    /// @author kongweiguang
    pub(super) fn select_tree_entry(
        &mut self,
        side: usize,
        endpoint: FileEndpoint,
        gesture: selection::SelectionGesture,
        cx: &mut Context<Self>,
    ) {
        if side == 0 && !endpoint_matches_locked_host(&endpoint, self.locked_left_host_id.as_ref())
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
            self.activate_side(side, cx);
        }
        let visible = self.panels[side]
            .tree
            .visible_endpoints(self.show_hidden_files);
        self.panels[side].tree.set_focused(Some(endpoint.clone()));
        self.panels[side]
            .tree
            .apply_selection(&endpoint, &visible, gesture);
        self.delete_confirmation = None;
        let selected = self.panels[side]
            .tree
            .selected_entries(self.show_hidden_files);
        let focused = self.panels[side]
            .tree
            .entry(&endpoint)
            .filter(|_| self.panels[side].tree.is_selected(&endpoint))
            .or_else(|| selected.first().cloned());
        self.panels[side].selected = focused;
        cx.notify();
    }

    /// The checkbox only affects a single complete endpoint. After that, the same node will be synchronized to the Kit Tree, and the focus of the tree interface will be restored.
    ///
    /// @author kongweiguang
    pub(super) fn toggle_tree_checkbox(
        &mut self,
        side: usize,
        endpoint: FileEndpoint,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_tree_entry(side, endpoint, selection::SelectionGesture::Toggle, cx);
        self.ensure_tree_widget(side, cx);
        if let Some(state) = self.panels[side]
            .tree_widget
            .as_ref()
            .map(|widget| widget.state.clone())
        {
            state.update(cx, |state, cx| state.focus(window, cx));
        }
    }
}

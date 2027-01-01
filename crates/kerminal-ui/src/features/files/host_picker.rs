//! Status of host selection and connection process events for sharing SFTP workpaces.
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, Context, Entity, Subscription, Window,
    component::input::{InputEvent, InputState},
};
use kerminal_application::ApplicationTaskExecutor;
use kerminal_domain::{files::FileEndpoint, identity::HostId};
use tokio_util::sync::CancellationToken;

use crate::{
    features::host_picker::{HostPickerGroup, HostPickerListKeyboardState},
    locale,
};

use super::{FilesPane, FilesPaneEvent, SftpHostChoice, localized_error};

/// The two browsing areas have separate requests and endpoints. It’s not possible to determine the destination of asynchronous notifications based on the active side.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilePaneSide {
    Left,
    Right,
}

impl FilePaneSide {
    /// The fixed index is consistent with the render order, ensuring that any out-of-bounds integer values are not passed in by the caller.
    ///
    /// @author kongweiguang
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Left => 0,
            Self::Right => 1,
        }
    }

    /// Converting the existing double-column component indexes to named side types resulted in an explicit rejection for unknown indexes.
    ///
    /// @author kongweiguang
    pub(crate) fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            _ => None,
        }
    }
}

/// The Root component is responsible for handling event consumption and establishing connections to existing hosts. The FilesPane component does not establish direct connections.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SftpHostRequested {
    pub host_id: HostId,
    pub side: FilePaneSide,
    pub generation: u64,
}

/// Request the Root to open the existing connection management process, rather than editing the host configuration directly in the file workspace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CreateSftpHostRequested {
    pub side: FilePaneSide,
    pub generation: u64,
}

/// The reading of host directories is independent of the current two file endpoints. The list only caches information that does not involve credentials.
#[derive(Default)]
pub(super) struct HostPickerState {
    pub(super) enabled: bool,
    pub(super) expanded_side: Option<FilePaneSide>,
    pub(super) target_unselected: [bool; 2],
    pub(super) target_pending: [bool; 2],
    pub(super) target_errors: [Option<String>; 2],
    pub(super) host_tabs: super::host_tabs::HostTabs,
    pub(super) target_generations: [u64; 2],
    requested_hosts: [Option<HostId>; 2],
    pub(super) restored_targets: bool,
    pub(super) targets_initialized: bool,
    pub(super) last_emitted_endpoints: Option<(FileEndpoint, Option<FileEndpoint>)>,
    pub(super) hosts: Vec<SftpHostChoice>,
    pub(super) groups: Vec<HostPickerGroup>,
    pub(super) loaded: bool,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
    pub(super) query: [String; 2],
    pub(super) generation: u64,
    cancellation: Option<CancellationToken>,
    pub(super) search_inputs: [Option<Entity<InputState>>; 2],
    pub(super) keyboard_states: [Option<Entity<HostPickerListKeyboardState>>; 2],
    search_subscriptions: [Option<Subscription>; 2],
}

impl Drop for HostPickerState {
    /// When Pane is closed or the picker is disabled, the reading of the configuration directory that is still in progress will be canceled.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        if let Some(cancellation) = self.cancellation.as_ref() {
            cancellation.cancel();
        }
    }
}

impl HostPickerState {
    /// Language switching only updates the placeholder, without re-creating the input entities or overriding the current search and focus.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_locale(&self, window: &mut Window, cx: &mut Context<FilesPane>) {
        for input in self.search_inputs.iter().flatten() {
            input.update(cx, |input, cx| {
                input.set_placeholder(
                    crate::locale::text("搜索主机…", "Search hosts…"),
                    window,
                    cx,
                )
            });
        }
    }
}

impl FilesPane {
    /// Host selection is only available in the central workspace. The local endpoint with a restored label should not be misidentified as a placeholder for a shared workspace.
    ///
    /// @author kongweiguang
    pub(crate) fn set_host_picker_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.host_picker.enabled == enabled {
            return;
        }
        self.host_picker.enabled = enabled;
        if enabled {
            if !self.host_picker.targets_initialized {
                self.host_picker.target_unselected = [
                    false,
                    !self.host_picker.restored_targets
                        && matches!(&self.panels[1].endpoint, FileEndpoint::Local { .. }),
                ];
                self.host_picker.targets_initialized = true;
            }
            self.initialize_host_tabs();
            if self.host_picker.target_unselected[1] && !self.host_picker.target_unselected[0] {
                self.active_side = 0;
            }
            self.host_picker.expanded_side = None;
            if self.host_picker.target_unselected[1] && self.initialized {
                self.invalidate_unselected_right_target();
            }
            self.reload_sftp_hosts(cx);
        } else {
            self.host_picker.expanded_side = None;
            for side in [FilePaneSide::Left, FilePaneSide::Right] {
                self.cancel_pending_host_selection(side, cx);
            }
            self.host_picker.query = [String::new(), String::new()];
            self.host_picker.groups.clear();
            self.host_picker.search_inputs = [None, None];
            self.host_picker.keyboard_states = [None, None];
            self.host_picker.search_subscriptions = [None, None];
            if let Some(cancellation) = self.host_picker.cancellation.take() {
                cancellation.cancel();
            }
            self.host_picker.generation = self.host_picker.generation.wrapping_add(1);
            self.host_picker.loading = false;
        }
        cx.notify();
    }

    /// Avoid creating search inputs unnecessarily. Keep track of input methods and focus management. Avoid reloading the directory list when the input field is already expanded.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_host_search_input(
        &mut self,
        side: FilePaneSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<InputState>> {
        if !self.host_picker.enabled {
            return None;
        }
        let index = side.index();
        if let Some(input) = self.host_picker.search_inputs[index].as_ref() {
            return Some(input.clone());
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::locale::text("搜索主机…", "Search hosts…"))
        });
        let subscription = cx.subscribe(&input, move |pane, input, event, cx| match event {
            InputEvent::Change => {
                pane.host_picker.query[index] = input.read(cx).value().to_string();
                if pane.host_picker.enabled {
                    pane.host_picker.expanded_side = Some(side);
                }
                cx.notify();
            }
            InputEvent::Focus
                if pane.host_picker.enabled && pane.host_picker.expanded_side != Some(side) =>
            {
                pane.host_picker.expanded_side = Some(side);
                pane.reload_sftp_hosts(cx);
                cx.notify();
            }
            _ => {}
        });
        self.host_picker.search_inputs[index] = Some(input.clone());
        self.host_picker.search_subscriptions[index] = Some(subscription);
        Some(input)
    }

    /// In the standalone keyboard mode, both the search box and the result list can be displayed simultaneously. There is no need for conflict between highlighting or scrolling operations.
    ///
    /// @author kongweiguang
    pub(super) fn ensure_host_keyboard_state(
        &mut self,
        side: FilePaneSide,
        cx: &mut Context<Self>,
    ) -> Entity<HostPickerListKeyboardState> {
        let index = side.index();
        if let Some(state) = self.host_picker.keyboard_states[index].as_ref() {
            return state.clone();
        }
        let state = cx.new(|_| HostPickerListKeyboardState::default());
        self.host_picker.keyboard_states[index] = Some(state.clone());
        state
    }

    /// The host list uses the generation for retries and collaborative cancels to reject late receipts. The configuration reading is not placed in the render phase.
    ///
    /// @author kongweiguang
    pub(super) fn reload_sftp_hosts(&mut self, cx: &mut Context<Self>) {
        if !self.host_picker.enabled {
            return;
        }
        if let Some(cancellation) = self.host_picker.cancellation.take() {
            cancellation.cancel();
        }
        self.host_picker.generation = self.host_picker.generation.wrapping_add(1).max(1);
        let generation = self.host_picker.generation;
        let cancellation = CancellationToken::new();
        self.host_picker.cancellation = Some(cancellation.clone());
        self.host_picker.loading = true;
        self.host_picker.error = None;
        let lookup = self.target_name_lookup.clone();
        let executor: ApplicationTaskExecutor = self.executor.clone();
        cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(cancellation, move |operation_cancellation| async move {
                    lookup.list_sftp_hosts(operation_cancellation).await
                })
                .await;
            cx.update(|app| {
                let _ = this.update(app, |pane, cx| {
                    if !pane.host_picker.enabled || pane.host_picker.generation != generation {
                        return;
                    }
                    pane.host_picker.cancellation = None;
                    pane.host_picker.loading = false;
                    match result {
                        Ok(directory) => {
                            pane.host_picker.hosts = directory.hosts;
                            pane.host_picker.groups = directory
                                .groups
                                .into_iter()
                                .map(|group| HostPickerGroup {
                                    id: group.id,
                                    title: group.name.into(),
                                })
                                .collect();
                            pane.host_picker.loaded = true;
                            pane.host_picker.error = None;
                            pane.reconcile_host_tabs(cx);
                        }
                        Err(error) => pane.host_picker.error = Some(localized_error(&error)),
                    }
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    /// Both sides share the same host directory, but each retains its own search function; the old closed event cannot be closed on the other side of the popover.
    ///
    /// @author kongweiguang
    pub(super) fn set_host_picker_open(
        &mut self,
        side: FilePaneSide,
        open: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.host_picker.enabled {
            return;
        }
        let next = if open {
            Some(side)
        } else if self.host_picker.expanded_side == Some(side) {
            None
        } else {
            return;
        };
        if self.host_picker.expanded_side == next {
            return;
        }
        self.host_picker.expanded_side = next;
        if open {
            // Saving the host information is handled by the Root form. Please refresh the page without overwriting any search criteria that have been entered.
            self.reload_sftp_hosts(cx);
        }
        cx.notify();
    }

    /// After selecting the result, clear the search; the set_value of Kit does not trigger a change, and the popover will not be re-opened.
    ///
    /// @author kongweiguang
    pub(super) fn clear_host_search(
        &mut self,
        side: FilePaneSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = side.index();
        self.host_picker.query[index].clear();
        if let Some(input) = self.host_picker.search_inputs[index].as_ref().cloned() {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    /// Before the host performs a pre-check, any transmissions that have not yet been sent will be revoked. All data from the original source will remain retained until the connection is established successfully.
    ///
    /// @author kongweiguang
    pub(super) fn request_sftp_host(
        &mut self,
        side: FilePaneSide,
        host_id: HostId,
        cx: &mut Context<Self>,
    ) {
        self.host_picker.expanded_side = None;
        let index = side.index();
        self.cancel_transfer_preparation_for_side(index, cx);
        self.cancel_pending_host_selection(side, cx);
        let generation = self.begin_host_selection(side);
        self.host_picker.requested_hosts[index] = Some(host_id.clone());
        cx.emit(SftpHostRequested {
            host_id,
            side,
            generation,
        });
        cx.notify();
    }

    /// In the creation process, it’s necessary to cancel any transmissions that haven’t been submitted yet. The configuration of the host will still be managed by the Root Connection Management window.
    ///
    /// @author kongweiguang
    pub(super) fn request_create_sftp_host(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        self.host_picker.expanded_side = None;
        self.cancel_transfer_preparation_for_side(side.index(), cx);
        self.cancel_pending_host_selection(side, cx);
        let generation = self.begin_host_selection(side);
        cx.emit(CreateSftpHostRequested { side, generation });
        cx.notify();
    }

    /// The new choice on the same side replaces the old request; the generation on the other side is not affected.
    ///
    /// @author kongweiguang
    fn begin_host_selection(&mut self, side: FilePaneSide) -> u64 {
        let index = side.index();
        let generation = self.host_picker.target_generations[index]
            .wrapping_add(1)
            .max(1);
        self.host_picker.target_generations[index] = generation;
        self.host_picker.target_pending[index] = true;
        self.host_picker.requested_hosts[index] = None;
        self.host_picker.target_errors[index] = None;
        generation
    }

    /// Clear the selections that are still to be completed in this generation, and advance to the next generation. External notifications cannot override subsequent navigations anymore.
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_host_selection(&mut self, side: FilePaneSide) {
        let index = side.index();
        self.host_picker.target_generations[index] = self.host_picker.target_generations[index]
            .wrapping_add(1)
            .max(1);
        self.host_picker.target_pending[index] = false;
        self.host_picker.requested_hosts[index] = None;
    }

    /// When the user changes their intention on this side, it will notify the Root to cancel the corresponding pre-check, thereby avoiding the old connection from blocking the new target.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_pending_host_selection(
        &mut self,
        side: FilePaneSide,
        cx: &mut Context<Self>,
    ) {
        let index = side.index();
        let pending = self.host_picker.target_pending[index]
            .then_some(self.host_picker.target_generations[index]);
        self.invalidate_host_selection(side);
        if let Some(generation) = pending {
            cx.emit(FilesPaneEvent::CancelHostSelection { side, generation });
        }
    }

    /// Before connecting to a pre-checked host or creating a new host record, the Root component will query the identity of the host on the same side, thereby avoiding any issues caused by the host being disconnected from the network.
    ///
    /// @author kongweiguang
    pub(crate) fn host_selection_is_current(&self, side: FilePaneSide, generation: u64) -> bool {
        let index = side.index();
        self.host_picker.enabled
            && self.host_picker.target_pending[index]
            && self.host_picker.target_generations[index] == generation
    }

    /// Pre-check only allows binding to the same generation as the original side. For the first
    /// time, if a host on the right side is selected, the existing default directory conventions
    /// can be used. By default, any changes to the starting point of the local machine still result
    /// in re-binding to the navigation system. Any late writes to the previous directory must be
    /// rejected.
    ///
    /// @author kongweiguang
    pub(crate) fn complete_host_selection(
        &mut self,
        side: FilePaneSide,
        generation: u64,
        endpoint: FileEndpoint,
        initial_local_directory: Option<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.host_selection_is_current(side, generation) {
            return false;
        }
        let index = side.index();
        let FileEndpoint::Remote { host_id, .. } = &endpoint else {
            self.fail_host_selection(
                side,
                generation,
                locale::text(
                    "主机返回了无效的文件目标。",
                    "The host returned an invalid file target.",
                )
                .to_string(),
                cx,
            );
            return false;
        };
        if self.host_picker.requested_hosts[index]
            .as_ref()
            .is_some_and(|expected| expected != host_id)
        {
            self.fail_host_selection(
                side,
                generation,
                locale::text(
                    "连接结果与所选主机不匹配。",
                    "The connection did not match the selected host.",
                )
                .to_string(),
                cx,
            );
            return false;
        }
        let apply_local_start = side == FilePaneSide::Right
            && super::should_apply_shared_host_local_start(
                self.host_picker.enabled,
                self.host_picker.target_unselected[1],
                &self.panels[0].endpoint,
                self.panels[0].navigation_history.is_initial(),
                self.locked_left_host_id.is_some(),
            );
        if apply_local_start && let Some(path) = initial_local_directory {
            let local = FileEndpoint::Local { path: path.clone() };
            self.local_directories[0] = path;
            if self.panels[0].endpoint != local {
                self.invalidate_file_action_presentation(0);
                self.panels[0].endpoint = local.clone();
                self.panels[0].navigation_history.reset(local.clone());
                self.panels[0].set_listing(None);
                self.panels[0].selected = None;
                self.panels[0].selection.clear();
                self.panels[0].tree.cancel_pending_requests();
                self.load_panel_at(0, local, cx);
            }
        }
        self.host_picker.target_pending[index] = false;
        self.host_picker.requested_hosts[index] = None;
        self.bind_selected_endpoint(side, endpoint, cx);
        true
    }

    /// Failure only terminates the pre-check process for that particular generation. The original directory and the files on the other side remain available.
    ///
    /// @author kongweiguang
    pub(crate) fn fail_host_selection(
        &mut self,
        side: FilePaneSide,
        generation: u64,
        message: String,
        cx: &mut Context<Self>,
    ) {
        if !self.host_selection_is_current(side, generation) {
            return;
        }
        let index = side.index();
        self.host_picker.target_pending[index] = false;
        self.host_picker.requested_hosts[index] = None;
        self.host_picker.target_errors[index] = Some(message.clone());
        self.status = Some(message);
        cx.notify();
    }

    /// When a user cancels a preview check or closes the created form, only the unsubmitted selections on the corresponding side are revoked.
    ///
    /// @author kongweiguang
    pub(crate) fn cancel_host_selection(
        &mut self,
        side: FilePaneSide,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self.host_selection_is_current(side, generation) {
            self.invalidate_host_selection(side);
            cx.notify();
        }
    }

    /// This machine chooses not to connect for pre-checking, but still proceeds with this generation to cancel the previous remote request.
    ///
    /// @author kongweiguang
    pub(super) fn request_local_host(&mut self, side: FilePaneSide, cx: &mut Context<Self>) {
        self.host_picker.expanded_side = None;
        self.cancel_pending_host_selection(side, cx);
        self.host_picker.target_errors[side.index()] = None;
        let endpoint = FileEndpoint::Local {
            path: self.local_directories[side.index()].clone(),
        };
        self.bind_selected_endpoint(side, endpoint, cx);
    }

    /// Each time a remote endpoint is added, a new tag is created. The local machine uses the existing tags to avoid creating duplicate entries for the same resource.
    ///
    /// @author kongweiguang
    pub(super) fn bind_selected_endpoint(
        &mut self,
        side: FilePaneSide,
        endpoint: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        self.add_host_tab(side, endpoint, cx);
    }

    /// The deduplicated activity targets have been published, along with clear instructions for how to implement them. The persistence of these settings is handled by Root.
    ///
    /// @author kongweiguang
    pub(super) fn emit_transfer_endpoints_changed(&mut self, cx: &mut Context<Self>) {
        if !self.host_picker.enabled || self.compact_layout || self.host_picker.target_unselected[0]
        {
            return;
        }
        let endpoints = (
            self.panels[0].endpoint.clone(),
            (!self.host_picker.target_unselected[1]).then(|| self.panels[1].endpoint.clone()),
        );
        if self.host_picker.last_emitted_endpoints.as_ref() == Some(&endpoints) {
            return;
        }
        self.host_picker.last_emitted_endpoints = Some(endpoints.clone());
        cx.emit(FilesPaneEvent::TransferEndpointsChanged {
            left: endpoints.0,
            right: endpoints.1,
        });
    }

    /// In the shared workspace, the placeholder on the right side is not a remote target.
    /// Therefore, duplicate local directory lists are not loaded or retained. The invalidation of
    /// the placeholder also revokes the ability to display write acknowledgments, but the backend
    /// still maintains its own status from busy to completed.
    ///
    /// @author kongweiguang
    fn invalidate_unselected_right_target(&mut self) {
        self.invalidate_file_action_presentation(1);
        let panel = &mut self.panels[1];
        panel.generation = panel.generation.wrapping_add(1);
        panel.loading = false;
        panel.requested_endpoint = None;
        panel.directory_error = None;
        panel.failed_directory = None;
        panel.set_listing(None);
        panel.selected = None;
        panel.selection.clear();
        panel.pending_selection = None;
        panel.tree.cancel_pending_requests();
    }
}

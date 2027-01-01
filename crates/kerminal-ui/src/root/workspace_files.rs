//! Press the stable TabId to restore non-terminal workspace resources, preventing different file panels from sharing the same variable directory state.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use gpui_kit::{AppContext as _, Context, Entity, SharedString, Subscription, Window};
use kerminal_application::{
    AppError, AppResult,
    platform::external_launch::ExternalTargetLease,
    preferences::ToolRailToolId,
    transfers::TransferOrigin,
    workspace::{
        WorkspaceFileAccess, WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTargetRef,
        WorkspaceTargetUnavailableReason,
    },
};
use kerminal_domain::{
    files::{ContainerRuntime, FileEndpoint, RemotePath},
    identity::{HostId, TabId},
};

use crate::features::{
    editor::EditorWorkspaceProjection,
    files::{
        ActivateEditorFileRequested, CreateSftpHostRequested, FilePaneSide, FilesPane,
        FilesPaneEvent, OpenFileRequested, SftpHostRequested,
    },
    workspace_controller::{WorkspaceRestoreFailure, WorkspaceRestoreItemId},
    workspace_tabs::WorkspaceFileTabAction,
};
// The sub-test module reuses the same cancel token type through glob; it is explicitly re-exported only during testing.
#[cfg(test)]
pub(super) use tokio_util::sync::CancellationToken;

use super::{CenterPanel, RootView};

#[path = "host_file_workspace.rs"]
mod host_file_workspace;
pub(super) use host_file_workspace::workspace_origins;

/// The Central Shared Workbench clearly distinguishes between independent transmission tags, ensuring that active tags in the background do not overwrite the workbench that the user has just opened.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum FilesWorkspaceSelection {
    #[default]
    Workbench,
    TransferTab(TabId),
}

impl FilesWorkspaceSelection {
    /// After disabling ACK, only the removed display sources will be corrected. Subsequent data from reducer snapshots will not be shared with the shared workbench due to the disabled backend tags.
    ///
    /// @author kongweiguang
    fn reconcile_removed_tab(
        &mut self,
        removed_id: &TabId,
        snapshot: Option<&WorkspaceSessionSnapshot>,
    ) {
        if !matches!(self, Self::TransferTab(tab_id) if tab_id == removed_id) {
            return;
        }
        *self = snapshot
            .and_then(|snapshot| {
                let active_id = snapshot.active_tab_id.as_ref()?;
                snapshot.terminal_tabs.iter().find_map(|tab| match tab {
                    WorkspaceSessionTab::SftpTransfer { id, .. }
                        if id == active_id && id != removed_id =>
                    {
                        Some(Self::TransferTab(id.clone()))
                    }
                    _ => None,
                })
            })
            .unwrap_or_default();
    }
}

/// The pop-up window only holds a weak reference to the original panel. Closing the tab will immediately revoke any remaining connectivity rights.
#[derive(Clone)]
struct FileHostKeyRetry {
    pane: gpui_kit::WeakEntity<FilesPane>,
    side: FilePaneSide,
    generation: u64,
    endpoint: FileEndpoint,
}

impl super::host_key::HostKeyRetryTarget for FileHostKeyRetry {
    /// The original panel must still be held within the current window. Any exit from the window or change of navigation will result in the cancellation of the pop-up message and the read-back of the investment data.
    fn is_current(&self, root: &RootView, cx: &Context<RootView>) -> bool {
        self.pane.upgrade().is_some_and(|pane| {
            !root.host_shutdown_requested
                && root.pending_quit_intent.is_none()
                && root.quit_ready_intent.is_none()
                && !root.is_cached_sftp_panel(&pane)
                && (root.files_pane.as_ref() == Some(&pane)
                    || root.sftp_panel.as_ref() == Some(&pane)
                    || root.workspace_files.files_panes().contains(&pane))
                && pane.read(cx).host_key_challenge_is_current(
                    self.side,
                    self.generation,
                    &self.endpoint,
                )
        })
    }

    /// After a successful read-back, only the captured endpoints will be reopened. It cannot follow the current active side or the selected host.
    fn resume(self, _: &mut RootView, _: &mut Window, cx: &mut Context<RootView>) {
        if let Some(pane) = self.pane.upgrade() {
            pane.update(cx, |pane, cx| {
                pane.retry_after_host_trust(self.side, self.generation, self.endpoint, cx)
            });
        }
    }
}

/// Each non-terminal tab retains its own descriptor, loading status, and SFTP panel entity.
#[derive(Default)]
pub(super) struct WorkspaceFileRuntime {
    tabs: BTreeMap<TabId, WorkspaceFileTabRuntime>,
    /// Internal documents are separated from the top-level identity. When migration is performed using the old TabId, it will not overwrite the host information.
    documents: BTreeMap<(TabId, TabId), WorkspaceFileTabRuntime>,
    /// Each directory requires a separate entity for browsing and subscription purposes. The directory state is not recreated when documents are updated.
    directories: BTreeMap<(TabId, TabId), (Entity<FilesPane>, FilesPaneSubscriptions)>,
    host_tab_scroll_handles: BTreeMap<TabId, gpui_kit::ScrollHandle>,
    /// Only the one-time transfer between the original document and the host directory is retained. Terminal bindings or write operations by the owner are not shared.
    right_browser_contexts: BTreeMap<TabId, RightBrowserContextHandoff>,
    snapshot_installed: bool,
}

/// Use documents and directories to define the expiration period of pure browsing privileges. The source panel or ownership for asynchronous operations is not retained.
struct RightBrowserContextHandoff {
    snapshot: crate::features::files::FileBrowserContextSnapshot,
    document: FileEndpoint,
    directory: FileEndpoint,
}

/// In the running state, only the resources related to that tab are occupied. There is no copying of files, nor any changes to the business entities within the snapshot.
struct WorkspaceFileTabRuntime {
    tab: WorkspaceSessionTab,
    status: WorkspaceFileRestoreState,
    endpoint: Option<FileEndpoint>,
    files_pane: Option<Entity<FilesPane>>,
    files_subscriptions: Option<FilesPaneSubscriptions>,
    external_target_lease: Option<ExternalTargetLease>,
    transient: bool,
    /// When the gate is in use, it retains the latest bilateral intentions so that the directory does not change but still recovers its original position.
    pending_transfer_endpoints: Option<(FileEndpoint, Option<FileEndpoint>)>,
}

impl WorkspaceFileTabRuntime {
    /// Only those endpoints that are actually running will be compared. Resumable descriptions are only parsed when they have not yet been assembled, to prevent temporary targets from being mistakenly identified as permanent files.
    ///
    /// @author kongweiguang
    fn matches_file_endpoint(&self, endpoint: &FileEndpoint) -> bool {
        let WorkspaceSessionTab::WorkspaceFile {
            target,
            path,
            source,
            ..
        } = &self.tab
        else {
            return false;
        };
        match self.endpoint.as_ref() {
            Some(current) => current == endpoint,
            None => workspace_file_endpoint_parts(target, path, *source)
                .is_ok_and(|current| &current == endpoint),
        }
    }
}

/// The root bridging and deletion observers of a FilesPane coexist and disappear together, ensuring that the workspace tab does not miss the security boundary.
pub(super) struct FilesPaneSubscriptions {
    _open_file: Subscription,
    _open_directory: Subscription,
    _directory_changed: Subscription,
    _activate_editor_file: Subscription,
    _sftp_host: Subscription,
    _create_sftp_host: Subscription,
    _delete_confirmation_observer: Subscription,
    _pane_events: Subscription,
}

/// It explicitly distinguishes between tabs that are not yet open, those that are available, and those that have encountered errors. Tabs that encountered errors remain in the runtime/snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WorkspaceFileRestoreState {
    Pending,
    Ready,
    Failed {
        failure: WorkspaceRestoreFailure,
        message: SharedString,
    },
}

/// The verified endpoint required for double-sided SFTP recovery; the default directory of the old tab continuation workspace, which lacks the initial local directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SftpTransferEndpoints {
    pub left: FileEndpoint,
    pub right: Option<FileEndpoint>,
    pub locked_left_host_id: Option<HostId>,
    pub initial_right_selection: Option<String>,
}

/// The type of recovery failure remains stable. The UI does not display any information about host configuration or errors related to the local file system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkspaceFileRestoreIssue {
    MissingTarget,
    UnsupportedTarget,
    InvalidPath,
    ExternalTarget,
    Unavailable(WorkspaceTargetUnavailableReason),
}

impl WorkspaceFileRuntime {
    /// Create the index to be restored based on the original snapshot. Avoid creating UI entities during the data callback process when there is no window available.
    pub fn from_snapshot(snapshot: &WorkspaceSessionSnapshot) -> Self {
        let mut tabs = BTreeMap::new();
        for tab in &snapshot.terminal_tabs {
            if matches!(tab, WorkspaceSessionTab::Terminal { .. }) {
                continue;
            }
            tabs.insert(
                tab.id().clone(),
                WorkspaceFileTabRuntime {
                    tab: tab.clone(),
                    status: WorkspaceFileRestoreState::Pending,
                    endpoint: None,
                    files_pane: None,
                    files_subscriptions: None,
                    external_target_lease: None,
                    transient: false,
                    pending_transfer_endpoints: None,
                },
            );
        }
        let host_tab_scroll_handles =
            tabs.iter()
                .map(|(id, runtime)| {
                    let handle = gpui_kit::ScrollHandle::new();
                    // The active documents during the cold recovery process also need to be displayed in the first frame. This ensures that long labels don’t hide the actual content from view.
                    if let WorkspaceSessionTab::FileWorkspace { state, .. } = &runtime.tab
                        && let Some(index) = state.active_item_id.as_ref().and_then(|active| {
                            // The host tag only renders documents. For cold recovery of scroll indexes, document numbers must also be used.
                            state
                                .items
                                .iter()
                                .filter(|item| {
                                    matches!(
                                        item,
                                        kerminal_application::workspace::FileWorkspaceItem::Document {
                                            ..
                                        }
                                    )
                                })
                                .position(|item| item.id() == active)
                        })
                    {
                        handle.scroll_to_item(index);
                    }
                    (id.clone(), handle)
                })
                .collect();
        Self {
            tabs,
            documents: BTreeMap::new(),
            directories: BTreeMap::new(),
            host_tab_scroll_handles,
            right_browser_contexts: BTreeMap::new(),
            snapshot_installed: true,
        }
    }

    /// Register only a persistent SFTP descriptor after the initial load, leaving actual FilesPane creation to restore.
    ///
    /// @author kongweiguang
    pub(super) fn register_pending_sftp_transfer_tab(&mut self, tab: WorkspaceSessionTab) -> bool {
        if !matches!(
            &tab,
            WorkspaceSessionTab::SftpTransfer {
                external_launch_id: None,
                ..
            }
        ) {
            return false;
        }
        self.register_pending_file_tab(tab)
    }

    /// Registration and snapshot submission are separated. This allows the Root to cancel the current round of operations when the CAS fails, without having to rebuild the existing file panel.
    ///
    /// @author kongweiguang
    fn register_pending_file_tab(&mut self, tab: WorkspaceSessionTab) -> bool {
        if !self.snapshot_installed || self.tabs.contains_key(tab.id()) {
            return false;
        }
        let tab_id = tab.id().clone();
        self.tabs.insert(
            tab_id,
            WorkspaceFileTabRuntime {
                tab,
                status: WorkspaceFileRestoreState::Pending,
                endpoint: None,
                files_pane: None,
                files_subscriptions: None,
                external_target_lease: None,
                transient: false,
                pending_transfer_endpoints: None,
            },
        );
        true
    }

    /// The complete endpoint determines the navigation identity. No new aliases can be created based on states such as “restored”, “pending restoration”, or “failed”.
    ///
    /// @author kongweiguang
    pub(super) fn tab_for_endpoint(&self, endpoint: &FileEndpoint) -> Option<TabId> {
        self.tabs.iter().find_map(|(id, runtime)| {
            if runtime.matches_file_endpoint(endpoint) {
                return Some(id.clone());
            }
            self.host_document_endpoints(id)
                .contains(endpoint)
                .then(|| id.clone())
        })
    }

    /// Only those file aliases that have been successfully assembled should be handed over to the closing coordinator. Tags that have not yet been restored cannot be accidentally deleted due to empty projections.
    ///
    /// @author kongweiguang
    pub(super) fn ready_file_endpoints(&self) -> Vec<(TabId, FileEndpoint)> {
        self.tabs
            .iter()
            .filter_map(|(id, runtime)| {
                if runtime.status != WorkspaceFileRestoreState::Ready
                    || !matches!(runtime.tab, WorkspaceSessionTab::WorkspaceFile { .. })
                {
                    return None;
                }
                runtime
                    .endpoint
                    .clone()
                    .map(|endpoint| (id.clone(), endpoint))
            })
            .collect()
    }

    /// The local container does not have a recoverable host identity; it is excluded from the unique persistent projection along with the external files.
    ///
    /// @author kongweiguang
    pub(super) fn transient_tab_ids(&self) -> BTreeSet<TabId> {
        self.tabs
            .iter()
            .filter(|(_, runtime)| runtime.transient)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Returns the IDs that have not been executed yet. The order is fixed, allowing for reliable recovery processes, and this approach does not rely on random iterations of the HashMap.
    ///
    /// @author kongweiguang
    pub fn pending_tab_ids(&self) -> Vec<TabId> {
        self.tabs
            .iter()
            .filter(|(_, tab)| tab.status == WorkspaceFileRestoreState::Pending)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Provide a SFTP tab for the Root render activity; each tab's directory and task view have independent FilesPane Entities.
    pub fn files_pane(&self, tab_id: &TabId) -> Option<Entity<FilesPane>> {
        self.tabs.get(tab_id)?.files_pane.clone()
    }

    /// Each independent transfer label corresponds to a different FilesPane. It’s not possible to use the background active label to make guesses about its identity.
    ///
    /// @author kongweiguang
    fn transfer_tab_for_pane(&self, pane: &Entity<FilesPane>) -> Option<TabId> {
        self.tabs.iter().find_map(|(id, runtime)| {
            (matches!(runtime.tab, WorkspaceSessionTab::SftpTransfer { .. })
                && runtime
                    .files_pane
                    .as_ref()
                    .is_some_and(|current| current.entity_id() == pane.entity_id()))
            .then(|| id.clone())
        })
    }

    /// Collects the entities of currently restored file panels, afin to update the cache during language switching without requiring the reconstruction of each workspace tab.
    ///
    /// @author kongweiguang
    pub(super) fn files_panes(&self) -> Vec<Entity<FilesPane>> {
        self.tabs
            .values()
            .filter_map(|tab| tab.files_pane.clone())
            .chain(self.directories.values().map(|(pane, _)| pane.clone()))
            .collect()
    }

    /// Provide the Root with the corresponding shared native editor documents. Do not use
    /// FileEndpoint as a new domain identity. The current directory does not impersonate the
    /// document; the document buffer and the host's actual connection anchor are maintained
    /// separately.
    /// @author kongweiguang
    pub fn file_endpoint(&self, tab_id: &TabId) -> Option<FileEndpoint> {
        if matches!(
            self.tabs.get(tab_id)?.tab,
            WorkspaceSessionTab::FileWorkspace { .. }
        ) {
            return self.host_active_document(tab_id);
        }
        self.tabs.get(tab_id)?.endpoint.clone()
    }

    /// The File Tab provides the right rail with parent directory information and its own
    /// connection ownership. It does not borrow any closed source terminals or re-establish session
    /// bindings. The compact browser only supports local connections via SFTP; containers still use
    /// dedicated browsing entries, and temporary targets must have an exact match to the lease.
    ///
    /// @author kongweiguang
    pub(super) fn file_browser_target(
        &self,
        tab_id: &TabId,
    ) -> Option<(FileEndpoint, Option<ExternalTargetLease>)> {
        let runtime = self.tabs.get(tab_id)?;
        if matches!(runtime.tab, WorkspaceSessionTab::FileWorkspace { .. }) {
            return self
                .host_browser_target(tab_id)
                .filter(|(endpoint, _)| !matches!(endpoint, FileEndpoint::Container { .. }));
        }
        if !matches!(runtime.tab, WorkspaceSessionTab::WorkspaceFile { .. }) {
            return None;
        }
        let endpoint = runtime.endpoint.as_ref()?;
        match endpoint {
            FileEndpoint::Local { .. } if runtime.external_target_lease.is_none() => {}
            FileEndpoint::Remote { host_id, .. } => {
                let lease = runtime.external_target_lease.as_ref();
                if lease.is_some_and(|lease| lease.host_id() != host_id)
                    || (host_id.as_str().starts_with("external:") && lease.is_none())
                {
                    return None;
                }
            }
            FileEndpoint::Local { .. } | FileEndpoint::Container { .. } => return None,
        }
        Some((
            crate::features::files::parent_endpoint(endpoint)?,
            runtime.external_target_lease.clone(),
        ))
    }

    /// Before closing a workspace alias, make sure that there are no other tags that still reference the same edited document.
    pub fn has_other_workspace_file_endpoint(
        &self,
        closing_tab_id: &TabId,
        endpoint: &FileEndpoint,
    ) -> bool {
        self.tabs.iter().any(|(tab_id, tab)| {
            tab_id != closing_tab_id && tab.endpoint.as_ref() == Some(endpoint)
        })
    }

    /// When multiple tabs share the same endpoint, the read-only policy takes the most restrictive value. Additionally, the endpoint identification boundaries used for navigation remain unchanged.
    ///
    /// @author kongweiguang
    pub fn workspace_file_requires_readonly(&self, endpoint: &FileEndpoint) -> bool {
        self.tabs.iter().any(|(owner, tab)| match &tab.tab {
            WorkspaceSessionTab::WorkspaceFile { access, .. } => {
                *access == WorkspaceFileAccess::Readonly && tab.matches_file_endpoint(endpoint)
            }
            WorkspaceSessionTab::FileWorkspace { state, .. } => state.items.iter().any(|item| {
                matches!(
                    item,
                    kerminal_application::workspace::FileWorkspaceItem::Document {
                        access: WorkspaceFileAccess::Readonly,
                        ..
                    }
                ) && self.host_document_endpoint(owner, item.id()).as_ref() == Some(endpoint)
            }),
            _ => false,
        })
    }

    /// Root allows us to map the items that need to be restored and any failed attempts to the corresponding status indicators in the workspace tabs.
    pub fn restore_state(&self, tab_id: &TabId) -> Option<&WorkspaceFileRestoreState> {
        self.tabs.get(tab_id).map(|tab| &tab.status)
    }

    /// The snapshot is installed only once after the first read; replacing active entities is not allowed when the gate is not closed.
    pub fn install_snapshot(&mut self, snapshot: &WorkspaceSessionSnapshot) -> AppResult<()> {
        if self.snapshot_installed {
            return Err(AppError::conflict(
                "非终端工作区仍持有活动资源，必须先完成关闭流程再替换快照",
            ));
        }
        *self = Self::from_snapshot(snapshot);
        Ok(())
    }

    /// Only explicit retries can restore the proper configuration; temporary files must be retained as they are, and cannot be reconstructed using persistent descriptors.
    pub fn retry_failed_tab(&mut self, tab_id: &TabId) -> bool {
        let Some(tab) = self.tabs.get_mut(tab_id) else {
            return false;
        };
        if !matches!(tab.status, WorkspaceFileRestoreState::Failed { .. }) {
            return false;
        }
        tab.status = WorkspaceFileRestoreState::Pending;
        if !tab.transient {
            tab.endpoint = None;
        }
        true
    }

    /// Update the recovery results and keep tab DTO available for indicating the reasons for failures, as well as for initiating explicit retries.
    fn set_result(
        &mut self,
        tab_id: &TabId,
        result: Result<Option<FileEndpoint>, (WorkspaceRestoreFailure, SharedString)>,
    ) {
        let Some(tab) = self.tabs.get_mut(tab_id) else {
            return;
        };
        match result {
            Ok(endpoint) => {
                tab.endpoint = endpoint;
                tab.status = WorkspaceFileRestoreState::Ready;
            }
            Err((failure, message)) => {
                tab.status = WorkspaceFileRestoreState::Failed { failure, message };
            }
        }
    }

    /// Install the independent FilesPane component and ensure that its root event group is properly activated. This helps prevent issues where the restored SFTP panel fails to synchronize files with the editor.
    ///
    /// @author kongweiguang
    fn set_files_pane(
        &mut self,
        tab_id: &TabId,
        pane: Entity<FilesPane>,
        subscriptions: FilesPaneSubscriptions,
    ) {
        let Some(tab) = self.tabs.get_mut(tab_id) else {
            return;
        };
        tab.files_pane = Some(pane);
        tab.files_subscriptions = Some(subscriptions);
        tab.status = WorkspaceFileRestoreState::Ready;
    }
}

impl RootView {
    /// The file panel indicates that both endpoints are being synchronized. Since the shared workspace does not belong to any persistent tags, only the individual instances involved are synchronized.
    ///
    /// @author kongweiguang
    fn sync_sftp_transfer_endpoints(
        &mut self,
        pane: &Entity<FilesPane>,
        left: &FileEndpoint,
        right: &Option<FileEndpoint>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self.workspace_files.transfer_tab_for_pane(pane) else {
            return;
        };
        let Some(runtime) = self.workspace_files.tabs.get_mut(&tab_id) else {
            return;
        };
        let endpoints = (left.clone(), right.clone());
        if runtime.pending_transfer_endpoints.as_ref() == Some(&endpoints) {
            return;
        }
        runtime.pending_transfer_endpoints = Some(endpoints);
        if self.flush_pending_sftp_transfer_endpoints(cx) {
            self.refresh_workspace_views(cx);
            self.persist_workspace_snapshot(cx);
        }
    }

    /// Only those endpoints that allow normal changes are synchronized during the synchronization process. After the tag is disabled, neither the description nor any retries for unknown submissions will be attempted.
    ///
    /// @author kongweiguang
    pub(super) fn flush_pending_sftp_transfer_endpoints(&mut self, cx: &mut Context<Self>) -> bool {
        let pending = self
            .workspace_files
            .tabs
            .iter()
            .filter_map(|(tab_id, runtime)| {
                (runtime.files_pane.is_some()
                    && matches!(runtime.tab, WorkspaceSessionTab::SftpTransfer { .. }))
                .then(|| {
                    runtime
                        .pending_transfer_endpoints
                        .clone()
                        .map(|endpoints| (tab_id.clone(), endpoints))
                })
                .flatten()
            })
            .collect::<Vec<_>>();
        if pending.is_empty() {
            return false;
        }
        let Some(controller) = self.workspace_controller.as_mut() else {
            self.status = Some(crate::locale::text(
                "文件目录已更改，但工作区未就绪，当前位置尚未保存。",
                "File directories changed, but the workspace is unavailable. Their positions are not saved yet.",
            ));
            cx.notify();
            return false;
        };
        let mut snapshot = controller.snapshot().clone();
        let mut changed_tabs = Vec::new();
        for (tab_id, (left, right)) in &pending {
            let Some(tab) = snapshot
                .terminal_tabs
                .iter_mut()
                .find(|tab| tab.id() == tab_id)
            else {
                continue;
            };
            match update_sftp_transfer_descriptor(tab, left, right) {
                Ok(()) => changed_tabs.push((tab_id.clone(), tab.clone())),
                Err(error) => {
                    self.status = Some(crate::locale::text(
                        format!("当前位置尚未保存：{}", error.public_message()),
                        format!(
                            "The current position is not saved: {}",
                            error.public_message()
                        ),
                    ));
                    cx.notify();
                    return false;
                }
            }
        }
        if changed_tabs.is_empty() {
            return false;
        }
        let changed = match controller.synchronize_snapshot(snapshot) {
            Ok(crate::features::workspace_controller::WorkspaceControllerEffect::Changed {
                ..
            }) => true,
            Ok(crate::features::workspace_controller::WorkspaceControllerEffect::Unchanged) => {
                false
            }
            Ok(
                crate::features::workspace_controller::WorkspaceControllerEffect::ResourceOperation(
                    _,
                ),
            ) => return false,
            Err(error) => {
                self.status = Some(crate::locale::text(
                    format!(
                        "文件目录已更改，当前位置尚未保存：{}",
                        error.public_message()
                    ),
                    format!(
                        "File directories changed but are not saved yet: {}",
                        error.public_message()
                    ),
                ));
                cx.notify();
                return false;
            }
        };
        for (tab_id, tab) in changed_tabs {
            if let Some(runtime) = self.workspace_files.tabs.get_mut(&tab_id) {
                runtime.tab = tab;
                runtime.pending_transfer_endpoints = None;
            }
        }
        changed
    }

    /// Bind the same group of typed Root bridges to each file view. The right rail panel in the
    /// cache cannot be used for navigation or root confirmation. The host selection reuses the
    /// connection pre-check and binds the shared workbench or independent tags, preventing the file
    /// view from establishing connections on its own. When creating a new host, the Root captures
    /// the source identity, and successful saves do not depend on the background activity
    /// transmission tags at that time. Only for successfully navigated files in the compact SFTP
    /// drawer, the target tag mask is dismissed; directories, failed operations, and other sources
    /// remain in their original views.
    ///
    /// @author kongweiguang
    pub(super) fn subscribe_files_pane_events(
        pane: &Entity<FilesPane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> FilesPaneSubscriptions {
        let open_file = cx.subscribe_in(
            pane,
            window,
            |root, source, event: &OpenFileRequested, window, cx| {
                if root.is_cached_sftp_panel(source) {
                    return;
                }
                let from_compact_sftp = root.compact_tool_drawer_open
                    && root.tool_rail_rendered_compact == (true, Some(ToolRailToolId::Sftp))
                    && root.sftp_panel.as_ref().is_some_and(|pane| pane == source);
                let source_is_right_browser =
                    root.sftp_panel.as_ref().is_some_and(|pane| pane == source);
                let source_view_mode = source_is_right_browser.then(|| source.read(cx).view_mode());
                let browser_context = source_is_right_browser
                    .then(|| {
                        let source = source.read(cx);
                        source
                            .current_directory_endpoint()
                            .same_filesystem(&event.endpoint)
                            .then(|| source.capture_file_browser_context(cx))
                            .flatten()
                    })
                    .flatten();
                let accepted = root.open_file_in_host_workspace_with_browser_context(
                    event.endpoint.clone(),
                    event.external_target_lease.clone(),
                    browser_context,
                    source_view_mode,
                    window,
                    cx,
                );
                if accepted && from_compact_sftp {
                    root.reveal_file_from_compact_sftp(&event.endpoint, window, cx);
                }
            },
        );
        let activate_editor_file = cx.subscribe_in(
            pane,
            window,
            |root, source, event: &ActivateEditorFileRequested, window, cx| {
                if root.is_cached_sftp_panel(source) {
                    return;
                }
                root.activate_open_editor_file(event.endpoint.clone(), window, cx);
            },
        );
        let sftp_host = cx.subscribe_in(
            pane,
            window,
            |root, source, event: &SftpHostRequested, _, cx| {
                root.request_file_sftp_host(
                    source,
                    event.side,
                    event.generation,
                    event.host_id.clone(),
                    cx,
                );
            },
        );
        let create_sftp_host = cx.subscribe_in(
            pane,
            window,
            |root, source, event: &CreateSftpHostRequested, window, cx| {
                root.begin_create_sftp_host_from_workbench(
                    source,
                    event.side,
                    event.generation,
                    window,
                    cx,
                );
            },
        );
        let delete_confirmation_observer =
            cx.observe_in(pane, window, |root, source, window, cx| {
                let active = source.read(cx).pending_global_dialog();
                if active && root.is_cached_sftp_panel(&source) {
                    return;
                }
                root.sync_file_delete_root_confirmation(source.clone(), active, window, cx);
            });
        let pane_events = cx.subscribe_in(
            pane,
            window,
            move |root, source, event: &FilesPaneEvent, window, cx| {
                if root.is_cached_sftp_panel(source) {
                    return;
                }
                match event {
                    FilesPaneEvent::HostKeyChallenge {
                        side,
                        generation,
                        endpoint,
                        issue,
                    } => {
                        root.present_host_key_issue(
                            issue.clone(),
                            FileHostKeyRetry {
                                pane: source.downgrade(),
                                side: *side,
                                generation: *generation,
                                endpoint: endpoint.clone(),
                            },
                            window,
                            cx,
                        );
                    }
                    FilesPaneEvent::TransferEndpointsChanged { left, right } => {
                        root.sync_sftp_transfer_endpoints(source, left, right, cx);
                    }
                    FilesPaneEvent::CancelHostSelection { side, generation } => {
                        root.cancel_file_sftp_selection(source, *side, *generation, cx);
                    }
                    FilesPaneEvent::ViewModeChanged(mode) => {
                        root.preferred_files_view_mode = *mode;
                    }
                }
            },
        );
        let open_directory = cx.subscribe_in(
            pane,
            window,
            |root,
             source,
             event: &crate::features::files::OpenDirectoryInWorkspaceRequested,
             window,
             cx| {
                if !root.is_cached_sftp_panel(source) {
                    root.open_directory_in_host_workspace(
                        event.endpoint.clone(),
                        event.lease.clone(),
                        window,
                        cx,
                    );
                }
            },
        );
        let directory_changed = cx.subscribe_in(
            pane,
            window,
            |root, source, event: &crate::features::files::FileWorkspaceDirectoryChanged, _, cx| {
                root.host_file_directory_changed(source, &event.endpoint, cx);
            },
        );
        FilesPaneSubscriptions {
            _open_file: open_file,
            _open_directory: open_directory,
            _directory_changed: directory_changed,
            _activate_editor_file: activate_editor_file,
            _sftp_host: sftp_host,
            _create_sftp_host: create_sftp_host,
            _delete_confirmation_observer: delete_confirmation_observer,
            _pane_events: pane_events,
        }
    }

    /// The navigation of accepted files only hides the temporary mask of the target tags; old
    /// panels, failures, and wide windows do not change the tool state. After the menu focus is
    /// lost, it is only transferred to the current editor or workspace. It cannot be restored to
    /// the previous terminal state before the drawer was opened.
    ///
    /// @author kongweiguang
    fn reveal_file_from_compact_sftp(
        &mut self,
        endpoint: &FileEndpoint,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.snapshot().active_tab_id.clone())
            .filter(|tab_id| {
                self.workspace_files.tab_for_endpoint(endpoint).as_ref() == Some(tab_id)
            })
        else {
            return;
        };
        if self.center_panel != CenterPanel::Editor
            || !self.compact_tool_drawer_open
            || self.tool_rail_rendered_compact != (true, Some(ToolRailToolId::Sftp))
        {
            return;
        }
        let return_to_editor = self
            .compact_drawer_focus_handle
            .contains_focused(window, cx)
            && !self.tool_panel_overlay_focus_is_blocked(window, cx);
        self.tool_rail_state
            .hide_compact_drawer_for_tab(Some(&tab_id));
        self.compact_tool_drawer_open = false;
        self.compact_drawer_return_focus = None;
        if return_to_editor {
            let focused = self.file_editor_workspace.clone().is_some_and(|editor| {
                editor.update(cx, |workspace, cx| {
                    workspace.focus_active_editor(window, cx)
                })
            });
            if !focused {
                window.focus(&self.focus_handle, cx);
            }
        }
        cx.notify();
    }

    /// Synchronize the current projection of the editor with the tag navigation. After the last editing page is closed, only the originally selected terminal will be returned, without creating or re-binding any sessions.
    ///
    /// @author kongweiguang
    pub(super) fn push_editor_workspace_projection(
        &mut self,
        projection: EditorWorkspaceProjection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_editor_navigation(&projection, window, cx);
        let active_tab_is_terminal = self
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                let snapshot = controller.snapshot();
                snapshot.active_tab_id.as_ref().is_some_and(|id| {
                    snapshot
                        .terminal_tabs
                        .iter()
                        .any(|tab| tab.id() == id && tab.terminal_layout().is_some())
                })
            });
        if !self.host_shutdown_requested
            && should_return_to_terminal_after_editor_close(
                self.center_panel,
                &projection,
                active_tab_is_terminal,
            )
        {
            self.set_center_panel(CenterPanel::Terminal, window, cx);
        }
    }

    /// Only the existing editor endpoints are switched. The files listed in the list will not be reopened, nor will the central page be changed after the switch.
    ///
    /// @author kongweiguang
    pub(super) fn activate_open_editor_file(
        &mut self,
        endpoint: FileEndpoint,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.file_editor_workspace.clone() else {
            return;
        };
        if editor_projection_contains_endpoint(&editor.read(cx).workspace_projection(), &endpoint)
            && self.activate_registered_host_document(&endpoint, window, cx)
        {
            return;
        }
        let activated = editor.update(cx, |workspace, cx| {
            let projection = workspace.workspace_projection();
            if !editor_projection_contains_endpoint(&projection, &endpoint) {
                return false;
            }
            workspace.activate_open_file(endpoint.clone(), cx)
        });
        if activated {
            if let Some(id) = self.workspace_files.tab_for_endpoint(&endpoint) {
                let event =
                    crate::features::workspace_tabs::WorkspaceTabEvent::Activate(id.clone());
                if self.handle_workspace_tab_event(&event, window, cx) {
                    self.activate_workspace_tab(&id, window, cx);
                }
                return;
            }
            self.set_center_panel(CenterPanel::Editor, window, cx);
        }
    }

    /// In the workspace load callback, which has no side effects, only the ID index is created. The Window Entity is left to handle the actual rendering process during its natural lifecycle.
    pub(super) fn install_workspace_file_snapshot(
        &mut self,
        snapshot: &WorkspaceSessionSnapshot,
    ) -> AppResult<()> {
        self.workspace_files.install_snapshot(snapshot)
    }

    /// When all non-terminal tabs are restored, the UI is only created on the actual Windows instance. Completed or failed operations are not re-launched.
    pub(super) fn restore_workspace_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pending = self.workspace_files.pending_tab_ids();
        for tab_id in pending {
            self.ensure_workspace_file_tab(&tab_id, window, cx);
        }
    }

    /// When creating resources with delay, only the current navigation tab determines the active
    /// buffer. When restored in the background, the navigation is not interrupted; if there is a
    /// failure, the original descriptor is retained. Extended content is managed by independent
    /// content hosts and cannot be instantiated repeatedly through the file restoration path.
    pub(super) fn ensure_workspace_file_tab(
        &mut self,
        tab_id: &TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self
            .workspace_files
            .tabs
            .get(tab_id)
            .map(|runtime| runtime.tab.clone())
        else {
            return;
        };
        if self
            .workspace_files
            .restore_state(tab_id)
            .is_some_and(|state| *state != WorkspaceFileRestoreState::Pending)
        {
            self.activate_workspace_file_tab(tab_id, cx);
            return;
        }

        match tab {
            WorkspaceSessionTab::FileWorkspace { .. } => {
                self.ensure_host_file_workspace(tab_id, window, cx);
            }
            WorkspaceSessionTab::WorkspaceFile {
                title,
                target,
                path,
                access,
                source,
                ..
            } => {
                let resolved = self
                    .workspace_files
                    .file_endpoint(tab_id)
                    .map(Ok)
                    .unwrap_or_else(|| workspace_file_endpoint_parts(&target, &path, source));
                let endpoint = match resolved {
                    Ok(endpoint) => endpoint,
                    Err(issue) => {
                        self.finish_workspace_file_restore(
                            tab_id,
                            Err(issue.restore_failure()),
                            issue.message(),
                            cx,
                        );
                        return;
                    }
                };
                let readonly = self
                    .workspace_files
                    .workspace_file_requires_readonly(&endpoint)
                    || access == kerminal_application::workspace::WorkspaceFileAccess::Readonly;
                let Some(editor) = self.file_editor_workspace.clone() else {
                    self.finish_workspace_file_restore(
                        tab_id,
                        Err(WorkspaceRestoreFailure::ResourceFailure),
                        crate::locale::text(
                            "文件编辑服务尚未配置。",
                            "The file editor service is unavailable.",
                        ),
                        cx,
                    );
                    return;
                };
                let activate = self
                    .workspace_controller
                    .as_ref()
                    .is_some_and(|controller| {
                        controller.snapshot().active_tab_id.as_ref() == Some(tab_id)
                    });
                let result = editor.update(cx, |workspace, cx| {
                    workspace.open_workspace_file(endpoint.clone(), title, readonly, activate, cx)
                });
                match result {
                    Ok(()) => self.finish_workspace_file_restore(
                        tab_id,
                        Ok(Some(endpoint)),
                        SharedString::default(),
                        cx,
                    ),
                    Err(error) => self.finish_workspace_file_restore(
                        tab_id,
                        Err(WorkspaceRestoreFailure::ResourceFailure),
                        error.public_message().into(),
                        cx,
                    ),
                }
            }
            WorkspaceSessionTab::SftpTransfer { .. } => {
                self.restore_sftp_transfer_tab(tab_id, tab, window, cx);
            }
            WorkspaceSessionTab::Unsupported { kind, .. } => {
                self.finish_workspace_file_restore(
                    tab_id,
                    Err(WorkspaceRestoreFailure::UnsupportedTab),
                    format!(
                        "{}{}{}",
                        crate::locale::text(
                            "当前版本无法恢复工作区标签类型“",
                            "This version cannot restore workspace tab type \"",
                        ),
                        kind,
                        crate::locale::text(
                            "”；原快照数据已保留。",
                            "\"; the original snapshot was kept.",
                        ),
                    )
                    .into(),
                    cx,
                );
            }
            WorkspaceSessionTab::Terminal { .. } | WorkspaceSessionTab::Extension { .. } => {}
        }
    }

    /// Failed items are only rerun when explicitly triggered by the user, to avoid rendering loops that repeatedly connect to invalid targets.
    pub(super) fn retry_workspace_file_tab(
        &mut self,
        tab_id: &TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace_files.retry_failed_tab(tab_id) {
            self.ensure_workspace_file_tab(tab_id, window, cx);
        }
    }

    /// Only after the Root completes the cleanup of the editor/transmission/external lease can the
    /// running resources of the TabId be removed. Additionally, based on the calibration file
    /// source from the snapshot taken after the reducer is shut down, any failures or cancellations
    /// will not affect this process, and it will not impact the shared workbench either.
    ///
    /// @author kongweiguang
    pub(super) fn remove_workspace_file_tab_after_close(&mut self, tab_id: &TabId) {
        self.workspace_files.right_browser_contexts.remove(tab_id);
        self.workspace_files.host_tab_scroll_handles.remove(tab_id);
        self.workspace_files
            .documents
            .retain(|(owner, _), _| owner != tab_id);
        self.workspace_files
            .directories
            .retain(|(owner, _), _| owner != tab_id);
        self.workspace_files.tabs.remove(tab_id);
        self.files_workspace_selection.reconcile_removed_tab(
            tab_id,
            self.workspace_controller
                .as_ref()
                .map(|controller| controller.snapshot()),
        );
    }

    /// Activated the endpoint for editing the workspace file in the shared editor. The readonly aliases still follow the most restrictive policy.
    pub(super) fn activate_workspace_file_tab(&mut self, tab_id: &TabId, cx: &mut Context<Self>) {
        let Some(runtime) = self.workspace_files.tabs.get(tab_id) else {
            return;
        };
        let Some(endpoint) = runtime.endpoint.clone() else {
            return;
        };
        let WorkspaceSessionTab::WorkspaceFile { title, .. } = &runtime.tab else {
            return;
        };
        let readonly = self
            .workspace_files
            .workspace_file_requires_readonly(&endpoint);
        if let Some(editor) = self.file_editor_workspace.clone() {
            let result = editor.update(cx, |workspace, cx| {
                workspace.open_workspace_file(endpoint, title.clone(), readonly, true, cx)
            });
            if let Err(error) = result {
                self.status = Some(error.public_message().into());
                cx.notify();
                return;
            }
            self.cancel_visible_transfer_preparation(cx);
            self.center_panel = CenterPanel::Editor;
            cx.notify();
        }
    }

    /// Synchronize the business results with the controller and Tab Runtime. If the recovery fails, do not modify the persistent workspace snapshot.
    ///
    /// @author kongweiguang
    fn finish_workspace_file_restore(
        &mut self,
        tab_id: &TabId,
        result: Result<Option<FileEndpoint>, WorkspaceRestoreFailure>,
        message: SharedString,
        cx: &mut Context<Self>,
    ) {
        let controller_result = result.as_ref().map(|_| ()).map_err(|failure| *failure);
        self.workspace_files
            .set_result(tab_id, result.map_err(|failure| (failure, message.clone())));
        if let Some(controller) = self.workspace_controller.as_mut()
            && let Err(error) = controller.record_restore_result(
                WorkspaceRestoreItemId::Tab(tab_id.clone()),
                controller_result,
            )
        {
            self.status = Some(error.public_message().into());
        }
        if !message.is_empty() {
            self.status = Some(message);
        }
        self.refresh_workspace_views(cx);
        cx.notify();
    }

    /// Restore the complete dual-panel SFTP layout; the temporary external launch remains in a state that cannot be restored.
    ///
    /// @author kongweiguang
    fn restore_sftp_transfer_tab(
        &mut self,
        tab_id: &TabId,
        tab: WorkspaceSessionTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let local_root = match std::env::current_dir() {
            Ok(path) => path,
            Err(_) => {
                self.finish_workspace_file_restore(
                    tab_id,
                    Err(WorkspaceRestoreFailure::ResourceFailure),
                    crate::locale::text(
                        "无法确定本地文件目录，SFTP 工作区未恢复。",
                        "The local file directory is unavailable; the SFTP workspace was not restored.",
                    ),
                    cx,
                );
                return;
            }
        };
        let endpoints = match sftp_transfer_endpoints(&tab, &local_root) {
            Ok(endpoints) => endpoints,
            Err(issue) => {
                self.finish_workspace_file_restore(
                    tab_id,
                    Err(issue.restore_failure()),
                    issue.message(),
                    cx,
                );
                return;
            }
        };
        let (Some(files), Some(transfers)) =
            (self.services.files.clone(), self.services.transfers.clone())
        else {
            self.finish_workspace_file_restore(
                tab_id,
                Err(WorkspaceRestoreFailure::ResourceFailure),
                crate::locale::text(
                    "文件或传输服务尚未配置，SFTP 工作区未恢复。",
                    "The file or transfer service is unavailable; the SFTP workspace was not restored.",
                ),
                cx,
            );
            return;
        };

        let executor = self.services.executor.clone();
        let right_endpoint = endpoints.right.clone();
        // The right side is only used to provide internal placeholders for entity construction. The open_workspace_transfer does not load this path.
        let initial_endpoint = right_endpoint
            .clone()
            .unwrap_or_else(|| FileEndpoint::Local {
                path: local_root.clone(),
            });
        let target_name_lookup = crate::features::files::FileTargetNameLookup::new(
            self.services.hosts.clone(),
            self.services.operations.clone(),
        );
        let pane = cx.new(|_| {
            FilesPane::new(
                files,
                transfers,
                executor,
                target_name_lookup,
                initial_endpoint,
            )
        });
        let density = super::preferences::current_interface_density(self);
        let open_result = pane.update(cx, |files, cx| {
            files.set_transfer_origin(Some(TransferOrigin::SftpWorkspace(tab_id.clone())), cx);
            files.set_interface_density(density, cx);
            files.open_workspace_transfer(
                endpoints.left.clone(),
                right_endpoint,
                None,
                endpoints.initial_right_selection.clone(),
                cx,
            )
        });
        if let Err(error) = open_result {
            self.finish_workspace_file_restore(
                tab_id,
                Err(WorkspaceRestoreFailure::ResourceFailure),
                error.public_message().into(),
                cx,
            );
            return;
        }
        pane.update(cx, |files, cx| files.set_host_picker_enabled(true, cx));
        let subscriptions = Self::subscribe_files_pane_events(&pane, window, cx);
        self.workspace_files
            .set_files_pane(tab_id, pane, subscriptions);
        self.finish_workspace_file_restore(tab_id, Ok(None), SharedString::default(), cx);
    }
}

impl RootView {
    /// The file tag action only accepts the exact endpoint corresponding to the current snapshot and the already ready runtime. Successful operations do not occupy the root-level error column.
    ///
    /// @author kongweiguang
    pub(super) fn handle_workspace_file_tab_action(
        &mut self,
        tab_id: &TabId,
        action: WorkspaceFileTabAction,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let snapshot_tab = self.workspace_controller.as_ref().and_then(|controller| {
            controller
                .snapshot()
                .terminal_tabs
                .iter()
                .find(|tab| tab.id() == tab_id)
                .cloned()
        });
        let Some(endpoint) =
            workspace_file_action_endpoint(tab_id, snapshot_tab.as_ref(), &self.workspace_files)
        else {
            self.status = Some(crate::locale::text(
                "文件标签目标已失效或尚未恢复；请重新打开该文件标签后重试。",
                "The file tab target is stale or not ready. Reopen the file tab and try again.",
            ));
            cx.notify();
            return;
        };

        match action {
            WorkspaceFileTabAction::CopyFullPath => {
                let Some(path) = workspace_file_full_path(&endpoint) else {
                    self.status = Some(crate::locale::text(
                        "此本地路径无法无损转换为剪贴板文本。",
                        "This local path cannot be represented losslessly as clipboard text.",
                    ));
                    cx.notify();
                    return;
                };
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(path));
                self.status = None;
                cx.notify();
            }
            WorkspaceFileTabAction::Reload => {
                let Some(editor) = self.file_editor_workspace.clone() else {
                    self.status = Some(crate::locale::text(
                        "文件编辑器当前不可用。",
                        "The file editor is unavailable.",
                    ));
                    cx.notify();
                    return;
                };
                if !editor_projection_contains_endpoint(
                    &editor.read(cx).workspace_projection(),
                    &endpoint,
                ) {
                    self.status = Some(crate::locale::text(
                        "该文件没有打开的编辑标签；请先在文件面板中打开文件。",
                        "This file is not open in the editor. Open it from the Files panel first.",
                    ));
                    cx.notify();
                    return;
                }
                let accepted = editor.update(cx, |workspace, cx| {
                    workspace.request_user_reload(endpoint.clone(), None, cx)
                });
                self.status = (!accepted).then(|| {
                    crate::locale::text(
                        "编辑器正忙或已有确认未完成；请先完成当前操作。",
                        "The editor is busy or another confirmation is pending. Finish that action first.",
                    )
                });
                cx.notify();
            }
        }
    }
}

/// Map the frozen WorkspaceFile targets to the FileService endpoint. It’s necessary to retain the original reasons for the corruption of these targets, and then verify the source protocol used during the transfer.
///
/// @author kongweiguang
fn workspace_file_endpoint_parts(
    target: &WorkspaceTargetRef,
    path: &str,
    source: kerminal_application::workspace::WorkspaceFileSource,
) -> Result<FileEndpoint, WorkspaceFileRestoreIssue> {
    if path.trim().is_empty() || path.chars().any(char::is_control) {
        return Err(WorkspaceFileRestoreIssue::InvalidPath);
    }
    // The decoder has identified the reason why the target is unavailable. However, the protocol mismatch check cannot cover this specific failure message.
    if let WorkspaceTargetRef::Unavailable { reason, .. } = target {
        return Err(WorkspaceFileRestoreIssue::Unavailable(*reason));
    }
    match (source, target) {
        (
            kerminal_application::workspace::WorkspaceFileSource::Sftp,
            WorkspaceTargetRef::Ssh { host_id },
        ) => ensure_persisted_host(host_id)?,
        (
            kerminal_application::workspace::WorkspaceFileSource::Container,
            WorkspaceTargetRef::DockerContainer { host_id, .. },
        ) => ensure_persisted_host(host_id)?,
        (kerminal_application::workspace::WorkspaceFileSource::Sftp, _)
        | (kerminal_application::workspace::WorkspaceFileSource::Container, _) => {
            return Err(WorkspaceFileRestoreIssue::UnsupportedTarget);
        }
        _ => {}
    }

    match target {
        WorkspaceTargetRef::Local { .. } => Ok(FileEndpoint::Local { path: path.into() }),
        WorkspaceTargetRef::Ssh { host_id } => {
            ensure_persisted_host(host_id)?;
            Ok(FileEndpoint::Remote {
                host_id: host_id.clone(),
                path: RemotePath::parse(path)
                    .map_err(|_| WorkspaceFileRestoreIssue::InvalidPath)?,
            })
        }
        WorkspaceTargetRef::DockerContainer {
            host_id,
            container_id,
            runtime,
            ..
        } => {
            ensure_persisted_host(host_id)?;
            if container_id.trim().is_empty() {
                return Err(WorkspaceFileRestoreIssue::MissingTarget);
            }
            Ok(FileEndpoint::Container {
                host_id: Some(host_id.clone()),
                runtime: match runtime {
                    kerminal_application::workspace::WorkspaceContainerRuntime::Docker => {
                        ContainerRuntime::Docker
                    }
                    kerminal_application::workspace::WorkspaceContainerRuntime::Podman => {
                        ContainerRuntime::Podman
                    }
                },
                container_id: container_id.clone(),
                path: RemotePath::parse(path)
                    .map_err(|_| WorkspaceFileRestoreIssue::InvalidPath)?,
            })
        }
        WorkspaceTargetRef::Telnet { .. }
        | WorkspaceTargetRef::Serial { .. }
        | WorkspaceTargetRef::PluginHost { .. } => {
            Err(WorkspaceFileRestoreIssue::UnsupportedTarget)
        }
        WorkspaceTargetRef::Unavailable { reason, .. } => {
            Err(WorkspaceFileRestoreIssue::Unavailable(*reason))
        }
    }
}

/// Persistent descriptions only accept recoverable local and saved SFTP targets; temporary connections and containers cannot borrow the identity of an old host.
///
/// @author kongweiguang
fn stored_sftp_transfer_endpoint(endpoint: &FileEndpoint) -> AppResult<(Option<HostId>, String)> {
    match endpoint {
        FileEndpoint::Local { path } => {
            let path = path
                .to_str()
                .filter(|path| !path.is_empty())
                .ok_or_else(|| AppError::invalid("本机路径无法无损保存"))?;
            Ok((None, path.to_owned()))
        }
        FileEndpoint::Remote { host_id, path } if !host_id.as_str().starts_with("external:") => {
            Ok((Some(host_id.clone()), path.as_str().to_owned()))
        }
        FileEndpoint::Remote { .. } | FileEndpoint::Container { .. } => {
            Err(AppError::invalid("当前端点不能保存为 SFTP 传输标签"))
        }
    }
}

/// Update the existing v3 fields and remove the old locks; the snapshot fields related to tag titles, groups, and users remain as described originally.
///
/// @author kongweiguang
fn update_sftp_transfer_descriptor(
    tab: &mut WorkspaceSessionTab,
    left: &FileEndpoint,
    right: &Option<FileEndpoint>,
) -> AppResult<()> {
    let (left_host, left_path) = stored_sftp_transfer_endpoint(left)?;
    let (right_host, right_path) = match right {
        Some(endpoint) => {
            let (host, path) = stored_sftp_transfer_endpoint(endpoint)?;
            (host, Some(path))
        }
        None => (None, None),
    };
    let WorkspaceSessionTab::SftpTransfer {
        machine_id,
        left_host_id,
        locked_left_host_id,
        right_host_id,
        external_launch_id,
        initial_left_path,
        initial_right_path,
        initial_right_selection,
        ..
    } = tab
    else {
        return Err(AppError::conflict("工作区标签不再是 SFTP 传输标签"));
    };
    if external_launch_id.is_some() {
        return Err(AppError::invalid("临时连接不能写入可恢复工作区"));
    }
    *machine_id = right_host
        .as_ref()
        .or(left_host.as_ref())
        .map(|host| host.as_str().to_owned())
        .unwrap_or_else(|| "local".to_owned());
    *left_host_id = left_host;
    *locked_left_host_id = None;
    *right_host_id = right_host;
    *initial_left_path = Some(left_path);
    *initial_right_path = right_path;
    *initial_right_selection = None;
    Ok(())
}

/// Construct endpoints based on the optional left or right starting paths; retain the original local workspace root directory semantics when the old snapshot lacks the left path.
///
/// @author kongweiguang
fn sftp_transfer_endpoints(
    tab: &WorkspaceSessionTab,
    local_root: &Path,
) -> Result<SftpTransferEndpoints, WorkspaceFileRestoreIssue> {
    let WorkspaceSessionTab::SftpTransfer {
        left_host_id,
        locked_left_host_id,
        right_host_id,
        external_launch_id,
        initial_left_path,
        initial_right_path,
        initial_right_selection,
        ..
    } = tab
    else {
        return Err(WorkspaceFileRestoreIssue::UnsupportedTarget);
    };
    if external_launch_id.is_some() {
        return Err(WorkspaceFileRestoreIssue::ExternalTarget);
    }
    if [initial_left_path.as_deref(), initial_right_path.as_deref()]
        .into_iter()
        .flatten()
        .any(|path| path.chars().any(char::is_control))
    {
        return Err(WorkspaceFileRestoreIssue::InvalidPath);
    }
    let left_host_id = locked_left_host_id.as_ref().or(left_host_id.as_ref());
    if let Some(host_id) = left_host_id {
        ensure_persisted_host(host_id)?;
    }
    if let Some(host_id) = right_host_id {
        ensure_persisted_host(host_id)?;
    }
    let left_path = initial_left_path
        .as_deref()
        .filter(|path| !path.trim().is_empty());
    let left = match left_host_id {
        Some(host_id) => FileEndpoint::Remote {
            host_id: host_id.clone(),
            path: RemotePath::parse(left_path.unwrap_or("/"))
                .map_err(|_| WorkspaceFileRestoreIssue::InvalidPath)?,
        },
        None => FileEndpoint::Local {
            path: left_path
                .map(Path::new)
                .map(Path::to_path_buf)
                .unwrap_or_else(|| local_root.to_path_buf()),
        },
    };
    let right = match right_host_id {
        Some(host_id) => Some(FileEndpoint::Remote {
            host_id: host_id.clone(),
            path: RemotePath::parse(initial_right_path.as_deref().unwrap_or("/"))
                .map_err(|_| WorkspaceFileRestoreIssue::InvalidPath)?,
        }),
        None => initial_right_path
            .as_deref()
            .filter(|path| !path.trim().is_empty())
            .map(|path| FileEndpoint::Local {
                path: Path::new(path).to_path_buf(),
            }),
    };
    Ok(SftpTransferEndpoints {
        left,
        right,
        locked_left_host_id: locked_left_host_id.clone(),
        initial_right_selection: initial_right_selection.clone(),
    })
}

/// The temporary external HostId has no valid credentials after the process exits. Therefore, reconnecting to an ordinary host with the same name is not allowed.
fn ensure_persisted_host(host_id: &HostId) -> Result<(), WorkspaceFileRestoreIssue> {
    if host_id.as_str().starts_with("external:") {
        Err(WorkspaceFileRestoreIssue::ExternalTarget)
    } else {
        Ok(())
    }
}

/// It creates a recoverable local connection to the specified SSH host. The default local directory of the host will be saved along with the tag, thereby preventing loss after a restart.
///
/// @author kongweiguang
pub(super) fn sftp_transfer_tab_for_host(
    id: TabId,
    host_id: HostId,
    initial_left_path: Option<String>,
    initial_right_path: &RemotePath,
    title: &str,
) -> WorkspaceSessionTab {
    WorkspaceSessionTab::SftpTransfer {
        id,
        tab_group_id: None,
        title: title.to_owned(),
        machine_id: host_id.as_str().to_owned(),
        left_host_id: None,
        locked_left_host_id: None,
        right_host_id: Some(host_id),
        external_launch_id: None,
        initial_left_path,
        initial_right_path: Some(initial_right_path.as_str().to_owned()),
        initial_right_selection: None,
    }
}

/// Only endpoints that are still active in the current Editor workspace can be activated. Clicking on such endpoints after the inhibition period has ended will be intercepted.
///
/// @author kongweiguang
fn editor_projection_contains_endpoint(
    projection: &EditorWorkspaceProjection,
    endpoint: &FileEndpoint,
) -> bool {
    projection.tabs.iter().any(|tab| &tab.endpoint == endpoint)
}

/// Only when the snapshot, recovery descriptor, and Ready runtime all point to the same TabId/endpoint are menu operations allowed.
///
/// @author kongweiguang
fn workspace_file_action_endpoint(
    tab_id: &TabId,
    snapshot_tab: Option<&WorkspaceSessionTab>,
    runtime: &WorkspaceFileRuntime,
) -> Option<FileEndpoint> {
    if matches!(
        snapshot_tab,
        Some(WorkspaceSessionTab::FileWorkspace { .. })
    ) {
        let registered = runtime.tabs.get(tab_id)?;
        return (registered.status == WorkspaceFileRestoreState::Ready
            && snapshot_tab == Some(&registered.tab))
        .then(|| runtime.host_active_document(tab_id))
        .flatten();
    }
    let WorkspaceSessionTab::WorkspaceFile {
        id,
        target,
        path,
        source,
        ..
    } = snapshot_tab?
    else {
        return None;
    };
    if id != tab_id {
        return None;
    }
    let runtime_tab = runtime.tabs.get(tab_id)?;
    if runtime_tab.status != WorkspaceFileRestoreState::Ready || runtime_tab.tab.id() != tab_id {
        return None;
    }
    if runtime_tab.transient {
        let WorkspaceSessionTab::WorkspaceFile {
            target: registered_target,
            path: registered_path,
            source: registered_source,
            ..
        } = &runtime_tab.tab
        else {
            return None;
        };
        return (target == registered_target
            && path == registered_path
            && source == registered_source)
            .then(|| runtime_tab.endpoint.clone())
            .flatten();
    }
    let endpoint = workspace_file_endpoint_parts(target, path, *source).ok()?;
    (runtime_tab.endpoint.as_ref() == Some(&endpoint)).then_some(endpoint)
}

/// The clipboard only copies file paths, without attaching any information about the host/container identity. Local paths that are not in UTF-8 format are not allowed to be copied.
///
/// @author kongweiguang
fn workspace_file_full_path(endpoint: &FileEndpoint) -> Option<String> {
    match endpoint {
        FileEndpoint::Local { path } => path.to_str().map(str::to_owned),
        FileEndpoint::Remote { path, .. } | FileEndpoint::Container { path, .. } => {
            Some(path.as_str().to_owned())
        }
    }
}

/// The "Empty Editor Projection" function does not serve as a navigation command. It only restores the view when the current temporary editing page is exhausted, and the selected items remain at their original state.
///
/// @author kongweiguang
fn should_return_to_terminal_after_editor_close(
    center_panel: CenterPanel,
    projection: &EditorWorkspaceProjection,
    active_tab_is_terminal: bool,
) -> bool {
    center_panel == CenterPanel::Editor && projection.tabs.is_empty() && active_tab_is_terminal
}

impl WorkspaceFileRestoreIssue {
    /// Successfully convert the failures in file restoration into a stable business category that can be used by the workspace reducer.
    fn restore_failure(self) -> WorkspaceRestoreFailure {
        match self {
            Self::MissingTarget | Self::ExternalTarget => WorkspaceRestoreFailure::MissingTarget,
            Self::Unavailable(reason) => WorkspaceRestoreFailure::UnavailableTarget(reason),
            Self::UnsupportedTarget => WorkspaceRestoreFailure::UnsupportedTab,
            Self::InvalidPath => WorkspaceRestoreFailure::UnavailableTarget(
                WorkspaceTargetUnavailableReason::Malformed,
            ),
        }
    }

    /// Map protocol errors, path errors, and temporary target errors into masked feedback in both English and Chinese.
    ///
    /// @author kongweiguang
    fn message(self) -> SharedString {
        match self {
            Self::MissingTarget => crate::locale::text(
                "工作区目标缺失或已失效；未切换到其他主机。",
                "The workspace target is missing or unavailable. No other host was selected.",
            ),
            Self::UnsupportedTarget => crate::locale::text(
                "此文件目标不支持当前文件服务协议。",
                "This file target is not supported by the configured file service.",
            ),
            Self::InvalidPath => crate::locale::text(
                "工作区文件路径无效；原快照数据已保留。",
                "The workspace file path is invalid. The original snapshot was kept.",
            ),
            Self::ExternalTarget => crate::locale::text(
                "此临时外部连接不能跨应用重启恢复；原标签仍保留。",
                "This temporary external connection cannot be restored after restart. The original tab was kept.",
            ),
            Self::Unavailable(reason) => crate::locale::text(
                match reason {
                    WorkspaceTargetUnavailableReason::Malformed
                    | WorkspaceTargetUnavailableReason::UnknownKind
                    | WorkspaceTargetUnavailableReason::InvalidHostId
                    | WorkspaceTargetUnavailableReason::MissingContainerId
                    | WorkspaceTargetUnavailableReason::UnknownRuntime => {
                        "工作区目标无法安全恢复；原快照数据已保留。"
                    }
                },
                "The workspace target could not be restored safely; the original snapshot was kept.",
            ),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_workspace_files.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/root_workspace_file_access.rs"]
mod file_access_tests;

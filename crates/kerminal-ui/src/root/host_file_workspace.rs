//! The host only possesses navigation and browsing capabilities; the actual content is uniquely held by the shared editor.
//!
//! @author kongweiguang

use super::*;
use kerminal_application::workspace::{FileWorkspaceItem, FileWorkspaceState, WorkspaceFileSource};

#[path = "host_file_workspace_directories.rs"]
mod directories;
#[path = "host_file_workspace_navigation.rs"]
mod navigation;
#[path = "host_file_workspace_projection.rs"]
mod projection;

#[cfg(test)]
#[path = "../../tests/unit/file_workspace_handoff_extra.rs"]
mod handoff_tests;
#[path = "host_file_workspace_render.rs"]
mod render;
#[path = "host_file_workspace_restore.rs"]
mod restore;
#[cfg(test)]
#[path = "../../tests/unit/root_host_file_workspace.rs"]
mod tests;

/// By replacing the path with a temporary one while retaining the actual file system identity, it’s possible to reduce the cost of using a container that can only be used temporarily.
fn endpoint_at_path(anchor: &FileEndpoint, path: &str) -> AppResult<FileEndpoint> {
    if path.is_empty() || path.chars().any(char::is_control) {
        return Err(AppError::invalid("文件工作区路径为空或包含控制字符"));
    }
    Ok(match anchor {
        FileEndpoint::Local { .. } => FileEndpoint::Local { path: path.into() },
        FileEndpoint::Remote { host_id, .. } => FileEndpoint::Remote {
            host_id: host_id.clone(),
            path: RemotePath::parse(path).map_err(|_| AppError::invalid("远端路径无效"))?,
        },
        FileEndpoint::Container {
            host_id,
            runtime,
            container_id,
            ..
        } => FileEndpoint::Container {
            host_id: host_id.clone(),
            runtime: *runtime,
            container_id: container_id.clone(),
            path: RemotePath::parse_container(path)
                .map_err(|_| AppError::invalid("容器路径无效"))?,
        },
    })
}

/// The local path must be preserved in a way that preserves its original state, without needing to be redefined through remote POSIX rules.
fn endpoint_path(endpoint: &FileEndpoint) -> AppResult<String> {
    match endpoint {
        FileEndpoint::Local { path } => path
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| AppError::invalid("本机路径无法无损保存")),
        FileEndpoint::Remote { path, .. } | FileEndpoint::Container { path, .. } => {
            Ok(path.to_string())
        }
    }
}

/// The old source alias is only used for querying purposes. The first item is always the host to which the new task actually belongs. When disabled, the frozen description is reused instead of the running state.
pub(in crate::root) fn workspace_origins(
    id: &TabId,
    state: &FileWorkspaceState,
) -> Vec<TransferOrigin> {
    let mut origins = vec![TransferOrigin::WorkspaceFile(id.clone())];
    for alias in &state.source_tab_ids {
        let origin = TransferOrigin::WorkspaceFile(alias.clone());
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    origins
}

impl WorkspaceFileRuntime {
    /// Both restored and failed hosts also participate in the file system deduplication process. Therefore, a second connection page cannot be generated before it is ready.
    pub(in crate::root) fn host_workspace_for_endpoint(
        &self,
        endpoint: &FileEndpoint,
    ) -> Option<TabId> {
        self.tabs.iter().find_map(|(id, runtime)| {
            matches!(runtime.tab, WorkspaceSessionTab::FileWorkspace { .. })
                .then(|| self.host_workspace_anchor(id))
                .flatten()
                .filter(|anchor| anchor.same_filesystem(endpoint))
                .map(|_| id.clone())
        })
    }

    /// Temporary targets are given priority over real endpoints. Persistent recovery is only derived from explicit targets, without relying on temporary terminals as a fallback option.
    pub(in crate::root) fn host_workspace_anchor(&self, id: &TabId) -> Option<FileEndpoint> {
        let runtime = self.tabs.get(id)?;
        let WorkspaceSessionTab::FileWorkspace { target, state, .. } = &runtime.tab else {
            return None;
        };
        if let Some(endpoint) = &runtime.endpoint {
            return Some(endpoint.clone());
        }
        let item = state.items.first()?;
        let source = match target {
            WorkspaceTargetRef::Local { .. } => WorkspaceFileSource::Local,
            WorkspaceTargetRef::Ssh { .. } => WorkspaceFileSource::Sftp,
            WorkspaceTargetRef::DockerContainer { .. } => WorkspaceFileSource::Container,
            _ => return None,
        };
        workspace_file_endpoint_parts(target, item.path(), source).ok()
    }

    /// The document key and host key use different indexes. When migration is performed using the old IDs, the host resources will not be overwritten.
    pub(in crate::root) fn host_document_endpoint(
        &self,
        owner: &TabId,
        item: &TabId,
    ) -> Option<FileEndpoint> {
        let runtime = self.tabs.get(owner)?;
        let WorkspaceSessionTab::FileWorkspace { state, .. } = &runtime.tab else {
            return None;
        };
        let FileWorkspaceItem::Document { path, source, .. } =
            state.items.iter().find(|entry| entry.id() == item)?
        else {
            return None;
        };
        let anchor = self.host_workspace_anchor(owner)?;
        // The source of the protocol cannot be erased by the workspace. Damaged descriptions cannot be read through the host endpoint to change the protocol.
        if (*source == WorkspaceFileSource::Sftp && !matches!(anchor, FileEndpoint::Remote { .. }))
            || (*source == WorkspaceFileSource::Container
                && !matches!(anchor, FileEndpoint::Container { .. }))
        {
            return None;
        }
        endpoint_at_path(&anchor, path).ok()
    }

    /// During directory activities, hidden documents should not be displayed as current files. This helps prevent issues related to saving and other contextual actions affecting the correct objects.
    pub(in crate::root) fn host_active_document(&self, owner: &TabId) -> Option<FileEndpoint> {
        let WorkspaceSessionTab::FileWorkspace { state, .. } = &self.tabs.get(owner)?.tab else {
            return None;
        };
        self.host_document_endpoint(owner, state.active_item_id.as_ref()?)
    }

    /// When the directory is active, provide a complete endpoint for the host context line. If the
    /// anchor point or path is invalid, it is better not to draw it at all, and never pretend
    /// another directory or document target as the current selection.
    ///
    /// @author kongweiguang
    pub(in crate::root) fn host_active_directory_endpoint(
        &self,
        owner: &TabId,
    ) -> Option<FileEndpoint> {
        let WorkspaceSessionTab::FileWorkspace { state, .. } = &self.tabs.get(owner)?.tab else {
            return None;
        };
        let active = state.active_item_id.as_ref()?;
        let FileWorkspaceItem::Directory { path, .. } =
            state.items.iter().find(|item| item.id() == active)?
        else {
            return None;
        };
        endpoint_at_path(&self.host_workspace_anchor(owner)?, path).ok()
    }

    /// Disable the host function to check all documents. It is not possible to apply dirty draft protection only for the current document.
    pub(in crate::root) fn host_document_endpoints(&self, owner: &TabId) -> Vec<FileEndpoint> {
        let Some(WorkspaceFileTabRuntime {
            tab: WorkspaceSessionTab::FileWorkspace { state, .. },
            ..
        }) = self.tabs.get(owner)
        else {
            return Vec::new();
        };
        state
            .items
            .iter()
            .filter_map(|item| self.host_document_endpoint(owner, item.id()))
            .collect()
    }

    /// The browser initializes from a reserved directory, rather than relying on the internal files whenever they are activated.
    pub(in crate::root) fn host_browser_target(
        &self,
        owner: &TabId,
    ) -> Option<(FileEndpoint, Option<ExternalTargetLease>)> {
        let runtime = self.tabs.get(owner)?;
        let WorkspaceSessionTab::FileWorkspace { state, .. } = &runtime.tab else {
            return None;
        };
        let path = state.items.iter().find_map(|item| match item {
            FileWorkspaceItem::Directory { path, .. } => Some(path),
            _ => None,
        })?;
        let endpoint = endpoint_at_path(&self.host_workspace_anchor(owner)?, path).ok()?;
        Some((endpoint, runtime.external_target_lease.clone()))
    }

    /// Each successful opening replaces the previous ownership; when the source is not a snapshot,
    /// the old value is discarded, and it cannot be used for this operation. The snapshot is only
    /// valid for the active documents and host directories at that time, to avoid replaying
    /// previous navigation during delayed mounting.
    ///
    /// @author kongweiguang
    pub(in crate::root) fn replace_right_browser_context(
        &mut self,
        owner: &TabId,
        document: &FileEndpoint,
        snapshot: Option<crate::features::files::FileBrowserContextSnapshot>,
    ) {
        self.right_browser_contexts.remove(owner);
        let Some(snapshot) = snapshot else { return };
        if self.host_active_document(owner).as_ref() != Some(document) {
            return;
        }
        let Some((directory, _)) = self.file_browser_target(owner) else {
            return;
        };
        self.right_browser_contexts.insert(
            owner.clone(),
            RightBrowserContextHandoff {
                snapshot,
                document: document.clone(),
                directory,
            },
        );
    }

    /// The snapshot is only consumed when the original document and the host directory are still valid. In other cases, it is discarded permanently and cannot be overwritten by subsequent user operations.
    ///
    /// @author kongweiguang
    pub(in crate::root) fn take_right_browser_context(
        &mut self,
        owner: &TabId,
    ) -> Option<crate::features::files::FileBrowserContextSnapshot> {
        let handoff = self.right_browser_contexts.remove(owner)?;
        if self.host_active_document(owner).as_ref() != Some(&handoff.document)
            || self
                .file_browser_target(owner)
                .is_none_or(|(directory, _)| directory != handoff.directory)
        {
            tracing::debug!("文件宿主的文档或目录已变化，丢弃待交接的右栏浏览快照");
            return None;
        }
        Some(handoff.snapshot)
    }

    /// When the top-level folder is closed, all internal directories must be collapsed. It’s not possible to only check the page that is currently displayed.
    pub(in crate::root) fn host_directory_panes(&self, owner: &TabId) -> Vec<Entity<FilesPane>> {
        self.directories
            .iter()
            .filter(|((id, _), _)| id == owner)
            .map(|(_, (pane, _))| pane.clone())
            .collect()
    }

    /// The right rail and the gate use the same source collection, ensuring that old recovery materials are not missed during the switching between files.
    pub(in crate::root) fn host_transfer_origins(&self, owner: &TabId) -> Vec<TransferOrigin> {
        match self.tabs.get(owner).map(|runtime| &runtime.tab) {
            Some(WorkspaceSessionTab::FileWorkspace { state, .. }) => {
                workspace_origins(owner, state)
            }
            _ => vec![TransferOrigin::WorkspaceFile(owner.clone())],
        }
    }

    /// After the controller completes the submission, the projection will be installed. In this way, both the main text and the directory structure remain unchanged, even when the tags are switched.
    fn install_host_descriptor(
        &mut self,
        tab: WorkspaceSessionTab,
        anchor: Option<FileEndpoint>,
        lease: Option<ExternalTargetLease>,
        transient: bool,
    ) {
        let id = tab.id().clone();
        let selection = |tab: &WorkspaceSessionTab| match tab {
            WorkspaceSessionTab::FileWorkspace { state, .. } => {
                state.active_item_id.as_ref().and_then(|active| {
                    // The host tag only renders documents. Scroll indexing must use document numbers, and directory items should not offset the index.
                    state
                        .items
                        .iter()
                        .filter(|item| matches!(item, FileWorkspaceItem::Document { .. }))
                        .position(|item| item.id() == active)
                        .map(|index| (active.clone(), index))
                })
            }
            _ => None,
        };
        let previous = self
            .tabs
            .get(&id)
            .and_then(|runtime| selection(&runtime.tab));
        let next = selection(&tab);
        let scroll = self.host_tab_scroll_handles.entry(id.clone()).or_default();
        // It only changes the order in which items are displayed when the application needs to be shown. In general, projections do not interfere with the user’s manual scrolling behavior.
        if previous != next
            && let Some((_, index)) = next
        {
            scroll.scroll_to_item(index);
        }
        if let Some(runtime) = self.tabs.get_mut(&id) {
            runtime.tab = tab;
            if anchor.is_some() {
                runtime.endpoint = anchor;
            }
            if lease.is_some() {
                runtime.external_target_lease = lease;
            }
            runtime.transient |= transient;
        } else {
            self.tabs.insert(
                id,
                WorkspaceFileTabRuntime {
                    tab,
                    status: WorkspaceFileRestoreState::Pending,
                    endpoint: anchor,
                    files_pane: None,
                    files_subscriptions: None,
                    external_target_lease: lease,
                    transient,
                    pending_transfer_endpoints: None,
                },
            );
        }
    }
}

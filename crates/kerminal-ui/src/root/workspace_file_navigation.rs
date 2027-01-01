//! File navigation reuses the existing edit buffers; Root only coordinates tab identity, close receipts and transient connection ownership.
//!
//! @author kongweiguang

use gpui_kit::{AppContext as _, Context, Window};
use kerminal_application::{
    AppError, AppResult,
    platform::external_launch::ExternalTargetLease,
    workspace::{
        WorkspaceContainerRuntime, WorkspaceFileAccess, WorkspaceFileSource, WorkspaceSessionTab,
        WorkspaceTargetRef,
    },
};
use kerminal_domain::{
    files::{ContainerRuntime, FileEndpoint},
    identity::TabId,
};

use crate::features::{
    editor::EditorWorkspaceProjection,
    workspace_controller::WorkspacePersistenceState,
    workspace_tabs::{WorkspaceTabEvent, WorkspaceTabProjection},
};

use super::{CenterPanel, RootView};

impl RootView {
    /// File events freeze the source endpoint and the independent connection scope; only accepted navigations are returned, and read failures are still displayed by the target page.
    ///
    /// @author kongweiguang
    pub(super) fn open_file_endpoint_with_lease(
        &mut self,
        endpoint: FileEndpoint,
        external_target_lease: Option<ExternalTargetLease>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.open_file_in_host_workspace(endpoint, external_target_lease, window, cx)
    }

    /// Internal tabs complete their own dirty-draft close gate first, then Root closes the corresponding navigation; background loads and exits never preempt user navigation.
    ///
    /// @author kongweiguang
    pub(super) fn sync_editor_navigation(
        &mut self,
        projection: &EditorWorkspaceProjection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host_shutdown_requested || self.pending_quit_intent.is_some() {
            self.editor_navigation_sync_pending = true;
            return;
        }
        let resource_pending = self
            .workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                controller.pending_resource_operation().is_some()
                    || matches!(
                        controller.persistence_state(),
                        WorkspacePersistenceState::Conflict { .. }
                            | WorkspacePersistenceState::OutcomeUnknown { .. }
                            | WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
                    )
            });
        self.editor_navigation_sync_pending = resource_pending;
        if !resource_pending {
            self.sync_host_editor_projection(projection, window, cx);
            let active_before_close = self
                .workspace_controller
                .as_ref()
                .and_then(|controller| controller.snapshot().active_tab_id.clone());
            let missing = self
                .workspace_files
                .ready_file_endpoints()
                .into_iter()
                .filter(|(_, endpoint)| {
                    !projection.tabs.iter().any(|tab| &tab.endpoint == endpoint)
                })
                .map(|(id, _)| id)
                .collect::<Vec<_>>();
            let active_was_closed = active_before_close.as_ref().is_some_and(|active| {
                self.nonterminal_workspace_tab_is_visible(active) && missing.contains(active)
            });
            for id in missing {
                self.handle_workspace_tab_event(&WorkspaceTabEvent::Close(id), window, cx);
            }
            if active_was_closed {
                self.activate_current_workspace_surface_after_close(window, cx);
                self.refresh_workspace_views(cx);
                return;
            }
            let active_file_id = self.workspace_controller.as_ref().and_then(|controller| {
                controller
                    .snapshot()
                    .terminal_tabs
                    .iter()
                    .find(|tab| {
                        controller.snapshot().active_tab_id.as_ref() == Some(tab.id())
                            && matches!(tab, WorkspaceSessionTab::WorkspaceFile { .. })
                    })
                    .map(|tab| tab.id().clone())
            });
            if self.center_panel == CenterPanel::Editor
                && let Some(active_id) = active_file_id
                && let Some(endpoint) = projection.active_endpoint.as_ref()
                && self.workspace_files.file_endpoint(&active_id).as_ref() != Some(endpoint)
                && let Some(id) = self.workspace_files.tab_for_endpoint(endpoint)
                && self.handle_workspace_tab_event(
                    &WorkspaceTabEvent::Activate(id.clone()),
                    window,
                    cx,
                )
            {
                self.activate_workspace_tab(&id, window, cx);
            }
        }
        self.refresh_workspace_views(cx);
    }

    /// After closing, the page is synchronized with the reducer successor; focus waits one more frame and verifies the generation and original owner — modals and new focus always win.
    /// Background tab closure does not go through this entry, so refreshes or cleanup cannot steal the current page.
    ///
    /// @author kongweiguang
    pub(super) fn activate_current_workspace_surface_after_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let expected_focus = window.focused(cx);
        let active = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.snapshot().active_tab_id.clone());
        if let Some(id) = active {
            self.activate_workspace_tab_surface(&id, false, window, cx);
            if !self.tool_panel_focus_is_blocked_except_snippet_editor(window, cx, false) {
                let navigation_generation = self.surface_navigation_generation;
                let focus_generation = self.pane_focus_intent_generation;
                let entity = cx.entity();
                window.on_next_frame(move |window, app| {
                    entity.update(app, |root, cx| {
                        if root.surface_navigation_generation == navigation_generation
                            && root.pane_focus_intent_generation == focus_generation
                            && window.focused(cx) == expected_focus
                            && !root.tool_panel_focus_is_blocked_except_snippet_editor(
                                window, cx, false,
                            )
                            && root
                                .workspace_controller
                                .as_ref()
                                .is_some_and(|controller| {
                                    controller.snapshot().active_tab_id.as_ref() == Some(&id)
                                })
                        {
                            root.activate_workspace_tab(&id, window, cx);
                        }
                    });
                });
            }
        } else {
            self.center_panel = CenterPanel::Terminal;
            self.set_reported_focus_session(None, cx);
            self.refresh_workspace_views(cx);
        }
    }

    /// Once the resource gate is released, only the latest editor projection is re-read, merging close intents accumulated while waiting — old files or targets are never replayed.
    ///
    /// @author kongweiguang
    pub(super) fn resume_editor_navigation_sync(&mut self, cx: &mut Context<Self>) {
        if !self.editor_navigation_sync_pending
            || self.host_shutdown_requested
            || self.pending_quit_intent.is_some()
            || self
                .workspace_controller
                .as_ref()
                .is_some_and(|controller| {
                    controller.pending_resource_operation().is_some()
                        || matches!(
                            controller.persistence_state(),
                            WorkspacePersistenceState::Conflict { .. }
                                | WorkspacePersistenceState::OutcomeUnknown { .. }
                                | WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
                        )
                })
        {
            return;
        }
        self.editor_navigation_sync_pending = false;
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(window_handle, move |_, window, app| {
                let _ = this.update(app, |root, cx| {
                    if let Some(editor) = root.file_editor_workspace.as_ref() {
                        let projection = editor.read(cx).workspace_projection();
                        root.push_editor_workspace_projection(projection, window, cx);
                    }
                });
            });
        })
        .detach();
    }

    /// The unsaved marker belongs only to the UI projection; the original file title and persisted descriptor keep their original text.
    ///
    /// @author kongweiguang
    pub(super) fn project_file_dirty_titles(
        &self,
        tabs: &mut [WorkspaceTabProjection],
        cx: &Context<Self>,
    ) {
        if let Some(controller) = self.workspace_controller.as_ref() {
            for projection in tabs.iter_mut() {
                let target = controller
                    .snapshot()
                    .terminal_tabs
                    .iter()
                    .find_map(|tab| match tab {
                        WorkspaceSessionTab::FileWorkspace { id, target, .. }
                            if id == &projection.id =>
                        {
                            Some(target)
                        }
                        _ => None,
                    });
                let resolved = match target {
                    Some(WorkspaceTargetRef::Ssh { host_id }) => self
                        .host_navigation
                        .as_ref()
                        .and_then(|navigation| navigation.read(cx).display_name_for(host_id))
                        .map(|name| (host_id.as_str(), name.to_string())),
                    Some(WorkspaceTargetRef::DockerContainer {
                        container_id,
                        container_name: Some(name),
                        ..
                    }) => Some((container_id.as_str(), name.clone())),
                    _ => None,
                };
                if let Some((identity, name)) = resolved
                    && let Some(suffix) = projection.title.as_ref().strip_prefix(identity)
                    && matches!(suffix, " · 文件" | " · Files")
                {
                    // Only replaces migration-generated ID placeholder names; custom host titles and persisted original text remain untouched.
                    projection.title = format!("{name}{suffix}").into();
                }
            }
        }
        let Some(editor) = self.file_editor_workspace.as_ref() else {
            return;
        };
        let projection = editor.read(cx).workspace_projection();
        for tab in tabs {
            let mut endpoints = self.workspace_files.host_document_endpoints(&tab.id);
            if let Some(endpoint) = self.workspace_files.file_endpoint(&tab.id) {
                endpoints.push(endpoint);
            }
            if projection
                .tabs
                .iter()
                .any(|file| file.dirty && endpoints.contains(&file.endpoint))
            {
                tab.title = format!("{} •", tab.title).into();
            }
        }
    }
}

/// The descriptor only expresses a recoverable target; local containers use temporary tabs, and the original endpoint is always retained by the runtime.
/// Titles extract names per the endpoint platform, preserving backslashes inside POSIX file names so the name is not truncated after navigation.
///
/// @author kongweiguang
pub(super) fn file_navigation_descriptor(
    endpoint: &FileEndpoint,
    lease: Option<&ExternalTargetLease>,
) -> AppResult<(WorkspaceSessionTab, bool)> {
    let (target, path, machine_id, source, transient) = match endpoint {
        FileEndpoint::Local { path } => (
            WorkspaceTargetRef::Local { profile_id: None },
            path.to_str()
                .ok_or_else(|| AppError::invalid("本机路径不能无损保存为工作区文本"))?
                .to_owned(),
            "local".to_owned(),
            WorkspaceFileSource::Local,
            false,
        ),
        FileEndpoint::Remote { host_id, path } => {
            let transient = host_id.as_str().starts_with("external:");
            if transient && lease.is_none_or(|lease| lease.host_id() != host_id) {
                return Err(AppError::conflict("临时文件目标缺少匹配的连接所有权"));
            }
            (
                WorkspaceTargetRef::Ssh {
                    host_id: host_id.clone(),
                },
                path.to_string(),
                host_id.as_str().to_owned(),
                WorkspaceFileSource::Sftp,
                transient,
            )
        }
        FileEndpoint::Container {
            host_id,
            runtime,
            container_id,
            path,
        } => {
            let transient = host_id.is_none()
                || host_id
                    .as_ref()
                    .is_some_and(|id| id.as_str().starts_with("external:"));
            if let Some(host_id) = host_id
                .as_ref()
                .filter(|id| id.as_str().starts_with("external:"))
                && lease.is_none_or(|lease| lease.host_id() != host_id)
            {
                return Err(AppError::conflict("临时容器文件目标缺少匹配的连接所有权"));
            }
            let target = host_id.as_ref().map_or(
                WorkspaceTargetRef::Local { profile_id: None },
                |host_id| WorkspaceTargetRef::DockerContainer {
                    host_id: host_id.clone(),
                    container_id: container_id.clone(),
                    runtime: match runtime {
                        ContainerRuntime::Docker => WorkspaceContainerRuntime::Docker,
                        ContainerRuntime::Podman => WorkspaceContainerRuntime::Podman,
                    },
                    container_name: None,
                    user: None,
                    workdir: None,
                },
            );
            (
                target,
                path.to_string(),
                format!("container:{container_id}"),
                WorkspaceFileSource::Container,
                transient,
            )
        }
    };
    if path.is_empty() || path.chars().any(char::is_control) {
        return Err(AppError::invalid("文件路径为空或包含控制字符"));
    }
    let title = match endpoint {
        FileEndpoint::Local { path } => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned()),
        FileEndpoint::Remote { .. } | FileEndpoint::Container { .. } => path
            .rsplit('/')
            .find(|part| !part.is_empty())
            .map(str::to_owned),
    }
    .unwrap_or_else(|| path.clone());
    Ok((
        WorkspaceSessionTab::WorkspaceFile {
            id: TabId::new(),
            tab_group_id: None,
            title,
            machine_id,
            target,
            path,
            root_path: None,
            access: WorkspaceFileAccess::Editable,
            source,
        },
        transient,
    ))
}

#[cfg(test)]
#[path = "../../tests/unit/root_workspace_file_navigation.rs"]
mod tests;

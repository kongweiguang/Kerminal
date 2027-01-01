//! Container acceptance only involves the current fixture view; if it fails, the snapshot is directly modified, bypassing production confirmation and the root target gate.
//!
//! @author kongweiguang

use std::future::Future;

use gpui_kit::{Bounds, Context, Entity, Pixels, Window};
use kerminal_application::{
    AppError,
    preferences::ToolRailToolId,
    workspace::{WorkspaceFileAccess, WorkspaceSessionTab, WorkspaceTargetRef},
};
use kerminal_domain::{
    files::{FileEndpoint, RemotePath},
    identity::{HostId, TabId},
    operations::{ComposeProjectTarget, ContainerAction, ContainerStatus},
    sessions::{SessionTarget, SshInitialCommand},
};

use crate::features::operations::OperationsView;

use crate::root::{RootView, RuntimePanePhase};

impl RootView {
    /// Exposes the actual rendering boundaries of the target binding editor to the backend acceptance process. This approach does not alter the existing content, nor does it generate any additional file requests.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_compose_editor_bounds(
        &self,
        host: &HostId,
        target: &ComposeProjectTarget,
        cx: &Context<Self>,
    ) -> Result<Option<(Bounds<Pixels>, Option<Bounds<Pixels>>)>, String> {
        self.right_rail_acceptance_container_view(host)?
            .read(cx)
            .right_rail_acceptance_compose_editor_bounds(host, target, cx)
    }

    /// The display status of the fixture items is limited to the current container view. Only read operations are available; no navigation actions are triggered by clicking on these items.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_compose_presentation(
        &self,
        host: &HostId,
        target: &ComposeProjectTarget,
        cx: &Context<Self>,
    ) -> Result<Option<(bool, bool, bool, bool, bool)>, String> {
        self.right_rail_acceptance_container_view(host)?
            .read(cx)
            .right_rail_acceptance_compose_presentation(host, target)
    }

    /// Please verify the unique ownership tags in the actual list before reading. Future only captures the endpoints of this round, without exposing any file services.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_read_compose_fixture(
        &self,
        host: &HostId,
        target: &ComposeProjectTarget,
        cx: &Context<Self>,
    ) -> Result<impl Future<Output = Result<String, String>> + Send + 'static + use<>, String> {
        let endpoint = compose_fixture_endpoint(host, target)?;
        let owned = self
            .right_rail_acceptance_compose_owned_state(host, target, cx)?
            .ok_or_else(|| "Compose fixture 列表尚未就绪".to_owned())?;
        if !matches!(owned.as_slice(), [(_, ContainerStatus::Running)]) {
            return Err("Compose fixture 缺少唯一运行中的归属容器".to_owned());
        }
        let files = self
            .services
            .files
            .clone()
            .ok_or_else(|| "文件服务不可用".to_owned())?;
        let executor = self.services.executor.clone();
        Ok(async move {
            executor
                .run(move |cancellation| async move {
                    let document = files
                        .read_text_file(cancellation, endpoint.clone(), 1024 * 1024)
                        .await?;
                    if document.endpoint != endpoint
                        || document.truncated
                        || document.content.trim().is_empty()
                    {
                        return Err(AppError::conflict(
                            "Compose fixture 文件读取不完整或目标不一致",
                        ));
                    }
                    Ok(document.content)
                })
                .await
                .map_err(|error| error.public_message().to_owned())
        })
    }

    /// This function opens a subscription entry for the Root file, requiring that the current terminal or file context still belong to the original project.
    ///
    /// @author kongweiguang
    pub fn open_right_rail_acceptance_compose_fixture_as_file(
        &mut self,
        host: &HostId,
        terminal_tab_id: &TabId,
        target: &ComposeProjectTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let endpoint = compose_fixture_endpoint(host, target)?;
        if !self.right_rail_acceptance_compose_fixture_context(host, terminal_tab_id, target, cx)?
            || self.root_confirmation_owner.is_some()
        {
            return Ok(false);
        }
        self.open_file_endpoint_with_lease(endpoint, None, window, cx);
        Ok(true)
    }

    /// The compose interface ensures that Operations events and Root live gates are synchronized, as well as the host and identity during file tab activities.
    ///
    /// @author kongweiguang
    pub fn request_right_rail_acceptance_compose_fixture_config(
        &mut self,
        host: &HostId,
        terminal_tab_id: &TabId,
        target: &ComposeProjectTarget,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let endpoint = compose_fixture_endpoint(host, target)?;
        if !self.right_rail_acceptance_compose_fixture_context(host, terminal_tab_id, target, cx)?
            || self.root_confirmation_owner.is_some()
        {
            return Ok(false);
        }
        let operations = self
            .right_rail_acceptance_operations_view(ToolRailToolId::Containers)
            .ok_or_else(|| "容器 Operations 视图不可用".to_owned())?;
        let Some(owned) = operations
            .read(cx)
            .right_rail_acceptance_compose_owned_state(host, target)?
        else {
            return Ok(false);
        };
        if !matches!(owned.as_slice(), [(_, ContainerStatus::Running)]) {
            return Err("Compose fixture 缺少唯一运行中的归属容器".to_owned());
        }
        let FileEndpoint::Remote { path, .. } = endpoint else {
            return Err("Compose fixture 端点不是 SSH 文件".to_owned());
        };
        operations.update(cx, |view, cx| {
            view.right_rail_acceptance_request_compose_config(host, target, path.as_str(), cx)
        })
    }

    /// It is also necessary to verify that the navigation system, operating state, and the editor’s identity, permissions, are all consistent with the actual text content. Any loaded or partially processed drafts must be confirmed to be ready before being used.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_compose_fixture_file_ready(
        &self,
        host: &HostId,
        target: &ComposeProjectTarget,
        expected: &str,
        readonly: bool,
        cx: &Context<Self>,
    ) -> Result<Option<TabId>, String> {
        let endpoint = compose_fixture_endpoint(host, target)?;
        let Some(controller) = self.workspace_controller.as_ref() else {
            return Ok(None);
        };
        let snapshot = controller.snapshot();
        let matching = compose_fixture_tabs(snapshot.terminal_tabs.as_slice(), host, &endpoint);
        if matching.len() > 1 {
            return Err("同一 Compose 文件出现多个导航标签".to_owned());
        }
        let Some((tab_id, item_id, access)) = matching.first().copied() else {
            return Ok(None);
        };
        let expected_access = if readonly {
            WorkspaceFileAccess::Readonly
        } else {
            WorkspaceFileAccess::Editable
        };
        let item_active = snapshot.terminal_tabs.iter().any(|tab| {
            matches!(tab,
                WorkspaceSessionTab::FileWorkspace { id, state, .. }
                    if id == tab_id && state.active_item_id.as_ref() == Some(item_id)
            )
        });
        if !item_active
            || *access != expected_access
            || snapshot.active_tab_id.as_ref() != Some(tab_id)
            || !matches!(self.center_panel, crate::root::CenterPanel::Editor)
            || self.workspace_files.file_endpoint(tab_id).as_ref() != Some(&endpoint)
            || !matches!(
                self.workspace_files.restore_state(tab_id),
                Some(crate::root::workspace_files::WorkspaceFileRestoreState::Ready)
            )
            || self.root_confirmation_owner.is_some()
        {
            return Ok(None);
        }
        let Some(editor) = self.file_editor_workspace.as_ref() else {
            return Err("文件编辑工作区不可用".to_owned());
        };
        let editor = editor.read(cx);
        let projection = editor.workspace_projection();
        let matches = projection
            .tabs
            .iter()
            .filter(|tab| tab.endpoint == endpoint)
            .collect::<Vec<_>>();
        if matches.len() > 1 {
            return Err("同一 Compose 文件出现多个编辑器缓冲".to_owned());
        }
        let Some(tab) = matches.first() else {
            return Ok(None);
        };
        let ready = tab.active
            && !tab.loading
            && !tab.dirty
            && tab.readonly == readonly
            && if readonly {
                editor.right_rail_acceptance_readonly_file_ready(&endpoint, expected, cx)
            } else {
                editor.right_rail_acceptance_file_ready(&endpoint, expected, cx)
            };
        Ok(ready.then(|| tab_id.clone()))
    }

    /// After it is ready, only the precise internal documents are closed, not the host pretending to close as a single file. The final confirmation still depends on the double projection disappearance.
    ///
    /// @author kongweiguang
    pub fn close_right_rail_acceptance_compose_fixture_file(
        &mut self,
        host: &HostId,
        target: &ComposeProjectTarget,
        expected: &str,
        readonly: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let Some(tab_id) = self.right_rail_acceptance_compose_fixture_file_ready(
            host, target, expected, readonly, cx,
        )?
        else {
            return Ok(false);
        };
        let endpoint = compose_fixture_endpoint(host, target)?;
        let item_id = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| {
                compose_fixture_tabs(&controller.snapshot().terminal_tabs, host, &endpoint)
                    .into_iter()
                    .find(|(owner, _, _)| *owner == &tab_id)
                    .map(|(_, item, _)| item.clone())
            })
            .ok_or_else(|| "Compose 内部文档已关闭".to_owned())?;
        self.close_host_file_item(&tab_id, &item_id, window, cx);
        Ok(true)
    }

    /// Both projections are considered to be closed only after all precise endpoints have been removed. This prevents any duplicate navigation or buffering issues that might occur during asynchronous closures.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_compose_fixture_file_closed(
        &self,
        host: &HostId,
        target: &ComposeProjectTarget,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        let endpoint = compose_fixture_endpoint(host, target)?;
        let Some(controller) = self.workspace_controller.as_ref() else {
            return Ok(false);
        };
        let nav_empty =
            compose_fixture_tabs(&controller.snapshot().terminal_tabs, host, &endpoint).is_empty();
        let editor_empty = self.file_editor_workspace.as_ref().is_some_and(|editor| {
            !editor
                .read(cx)
                .workspace_projection()
                .tabs
                .iter()
                .any(|tab| tab.endpoint == endpoint)
        });
        Ok(nav_empty && editor_empty)
    }

    /// Both the active terminal and the projected files are verified against their actual contexts, thereby preventing any attempts to send requests from the backend terminal to other hosts.
    ///
    /// @author kongweiguang
    fn right_rail_acceptance_compose_fixture_context(
        &self,
        host: &HostId,
        terminal_tab_id: &TabId,
        target: &ComposeProjectTarget,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        let endpoint = compose_fixture_endpoint(host, target)?;
        let Some(active) = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.snapshot().active_tab_id.as_ref())
        else {
            return Ok(false);
        };
        if active == terminal_tab_id {
            return self.right_rail_acceptance_compose_terminal_context_ready(
                host,
                terminal_tab_id,
                target,
                cx,
            );
        }
        if self.workspace_files.file_endpoint(active).as_ref() != Some(&endpoint) {
            return Err("活动标签不是本轮 Compose fixture 文件或终端".to_owned());
        }
        self.right_rail_acceptance_compose_context_ready(host, active, target, cx)
    }

    /// The compose acceptance only reads the complete project snapshot from the current host’s fixture, without searching for containers with the same name across different hosts.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_compose_owned_state(
        &self,
        host: &HostId,
        target: &ComposeProjectTarget,
        cx: &Context<Self>,
    ) -> Result<Option<Vec<(String, ContainerStatus)>>, String> {
        self.right_rail_acceptance_container_view(host)?
            .read(cx)
            .right_rail_acceptance_compose_owned_state(host, target)
    }

    /// After the project is demolished, it can still be selected as a known target through the original host view. Switching to other projects with the same name is not allowed.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_select_owned_compose(
        &mut self,
        host: &HostId,
        target: &ComposeProjectTarget,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        self.right_rail_acceptance_container_view(host)?
            .update(cx, |view, cx| {
                view.right_rail_acceptance_select_owned_compose(host, target, cx)
            })
    }

    /// The actual root confirmation must still correspond to the original host and the complete project. Other modes cannot be considered as confirmation of removal.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_compose_down_confirmation_ready(
        &self,
        host: &HostId,
        target: &ComposeProjectTarget,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        self.right_rail_acceptance_container_view(host)?
            .read(cx)
            .right_rail_acceptance_compose_down_confirmation_ready(host, target)
    }

    /// Cancel only calls the shutdown path in the production mode. The subsequent status must be confirmed by reading-back from the original host list.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_cancel_compose_down(
        &mut self,
        host: &HostId,
        target: &ComposeProjectTarget,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.right_rail_acceptance_container_view(host)?
            .update(cx, |view, cx| {
                view.right_rail_acceptance_cancel_compose_down(host, target, cx)
            })
    }

    /// Events are submitted through Operations and Root live gate mechanisms. The Compose service is not used directly for this purpose.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_confirm_compose_down(
        &mut self,
        host: &HostId,
        target: &ComposeProjectTarget,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.right_rail_acceptance_container_view(host)?
            .update(cx, |view, cx| {
                view.right_rail_acceptance_confirm_compose_down(host, target, cx)
            })
    }

    /// The log must come from the actual grid where the current writable log PTY is located; neither the host’s regular shell nor the old snapshot can satisfy the read-back requirement.
    pub fn right_rail_acceptance_container_logs_text(
        &self,
        host: &HostId,
        id: &str,
    ) -> Result<Option<String>, String> {
        for (_, pane) in self.workspace_runtime.panes() {
            let Some(SessionTarget::Ssh(target)) = pane.target.as_ref() else {
                continue;
            };
            let Some(SshInitialCommand::Process { program, args }) = target.command.as_ref() else {
                continue;
            };
            if &target.host_id != host
                || !matches!(program.as_str(), "docker" | "podman")
                || args
                    .iter()
                    .map(String::as_str)
                    .ne(["logs", "--tail", "200", "-f", id])
                || !pane.transient
                || pane.phase != RuntimePanePhase::Ready
            {
                continue;
            }
            let Some(session_id) = pane.session_id.as_ref() else {
                continue;
            };
            let Some(binding) = self.terminal_view_bindings.get(session_id) else {
                continue;
            };
            if !self.pane_input_handlers.contains_key(session_id) {
                continue;
            }
            let Some(snapshot) = self.terminal_snapshot_for_binding(binding) else {
                continue;
            };
            let text = snapshot
                .rows
                .iter()
                .map(|row| {
                    row.runs
                        .iter()
                        .map(|run| run.text.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            return Ok(Some(text));
        }
        Ok(None)
    }

    /// After verifying the activity panel, the original view is obtained. If the test fails to achieve the desired goal, it must be considered a failure. No changes can be made in the left-hand column.
    fn right_rail_acceptance_container_view(
        &self,
        host: &HostId,
    ) -> Result<Entity<OperationsView>, String> {
        if self.right_rail_acceptance_active_tool() != Some(ToolRailToolId::Containers)
            || self.right_rail_acceptance_fixture_binding(host)?.is_none()
        {
            return Err("容器验收已离开原 fixture SSH pane".to_owned());
        }
        self.right_rail_acceptance_operations_view(ToolRailToolId::Containers)
            .ok_or_else(|| "容器验收视图不可用".to_owned())
    }

    /// The status is derived from the notification messages in the production list. Additionally, the container ID is retained to avoid misidentifying new objects during restart operations.
    pub fn right_rail_acceptance_container_state(
        &self,
        host: &HostId,
        name: &str,
        cx: &Context<Self>,
    ) -> Result<Option<(String, ContainerStatus)>, String> {
        self.right_rail_acceptance_container_view(host)?
            .read(cx)
            .right_rail_acceptance_container_state(host, name)
    }

    /// It has been confirmed that the object is still created using the original production method. The Root uses existing events to handle modal and focus-related constraints.
    pub fn right_rail_acceptance_open_container_lifecycle_confirmation(
        &mut self,
        host: &HostId,
        name: &str,
        action: ContainerAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.right_rail_acceptance_container_view(host)?
            .update(cx, |view, cx| {
                view.right_rail_acceptance_open_container_lifecycle_confirmation(
                    host, name, action, window, cx,
                )
            })
    }

    /// Wait for the original Operations to be ready. Do not consider the event that was triggered as confirmation that the mount has been completed.
    pub fn right_rail_acceptance_container_confirmation_ready(
        &self,
        host: &HostId,
        name: &str,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        self.right_rail_acceptance_container_view(host)?
            .read(cx)
            .right_rail_acceptance_container_confirmation_ready(host, name)
    }

    /// Cancel and go through the same production shutdown process, retaining the objects and lists that have not been executed for read-back purposes.
    pub fn right_rail_acceptance_cancel_container_confirmation(
        &mut self,
        host: &HostId,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.right_rail_acceptance_container_view(host)?
            .update(cx, |view, cx| {
                view.right_rail_acceptance_cancel_container_confirmation(host, name, cx)
            })
    }

    /// Submissions still need to be verified against both frozen tickets and normal events. The testing does not directly involve calling any changes to the application services.
    pub fn right_rail_acceptance_confirm_container_confirmation(
        &mut self,
        host: &HostId,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.right_rail_acceptance_container_view(host)?
            .update(cx, |view, cx| {
                view.right_rail_acceptance_confirm_container_confirmation(host, name, cx)
            })
    }

    /// The startup of “main” is handled directly, without the need for confirmation processes like stopping or restarting.
    pub fn right_rail_acceptance_start_container(
        &mut self,
        host: &HostId,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.right_rail_acceptance_container_view(host)?
            .update(cx, |view, cx| {
                view.right_rail_acceptance_start_container(host, name, cx)
            })
    }

    /// For log entry delegation to create a working area, it is necessary to check the actual terminal targets and outputs later.
    pub fn right_rail_acceptance_request_container_logs(
        &mut self,
        host: &HostId,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.right_rail_acceptance_container_view(host)?
            .update(cx, |view, cx| {
                view.right_rail_acceptance_request_container_logs(host, name, cx)
            })
    }

    /// The startup time of the actual inspect proves that Restart cannot be impersonated using the same Running state before and after the operation.
    pub fn right_rail_acceptance_container_started_at(
        &self,
        host: &HostId,
        id: &str,
        cx: &Context<Self>,
    ) -> Result<Option<String>, String> {
        self.right_rail_acceptance_container_view(host)?
            .read(cx)
            .right_rail_acceptance_container_started_at(host, id)
    }
}

/// It only creates a unique Compose file within the current namespace. All parameters must point to the same host and run ID.
///
/// @author kongweiguang
fn compose_fixture_endpoint(
    host: &HostId,
    target: &ComposeProjectTarget,
) -> Result<FileEndpoint, String> {
    let run_id = target
        .project
        .strip_prefix("kerminal-rr-compose-")
        .filter(|id| {
            id.len() == 12
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
        .ok_or_else(|| "Compose fixture 项目缺少有效运行 ID".to_owned())?;
    let root = format!("/run/kerminal-right-rail-{run_id}");
    let file = format!("{root}/compose.yml");
    if target.host_id.as_ref() != Some(host)
        || target.working_dir != root
        || target.config_files.len() != 1
        || target.config_files.first().map(String::as_str) != Some(file.as_str())
    {
        return Err("Compose fixture 宿主、目录或唯一配置路径不匹配".to_owned());
    }
    Ok(FileEndpoint::Remote {
        host_id: host.clone(),
        path: RemotePath::parse(&file).map_err(|_| "Compose fixture 文件路径无效".to_owned())?,
    })
}

/// The nested description checks the host, path, title, directory, and legitimate sources simultaneously. Duplicate documents cannot be masked by a single runtime index.
///
/// @author kongweiguang
fn compose_fixture_tabs<'a>(
    tabs: &'a [WorkspaceSessionTab],
    host: &HostId,
    endpoint: &FileEndpoint,
) -> Vec<(&'a TabId, &'a TabId, &'a WorkspaceFileAccess)> {
    use kerminal_application::workspace::{FileWorkspaceItem, WorkspaceFileSource};
    let FileEndpoint::Remote { path, .. } = endpoint else {
        return Vec::new();
    };
    let Some((root, name)) = path.as_str().rsplit_once('/') else {
        return Vec::new();
    };
    let mut matching = Vec::new();
    for tab in tabs {
        let WorkspaceSessionTab::FileWorkspace {
            id,
            target: WorkspaceTargetRef::Ssh { host_id },
            state,
            ..
        } = tab
        else {
            continue;
        };
        if host_id != host {
            continue;
        }
        for item in &state.items {
            if let FileWorkspaceItem::Document {
                id: item_id,
                title,
                path: tab_path,
                root_path,
                access,
                source,
                ..
            } = item
                && tab_path == path.as_str()
                && title == name
                && match source {
                    WorkspaceFileSource::Sftp => root_path.is_none(),
                    WorkspaceFileSource::ComposeYaml => root_path.as_deref() == Some(root),
                    WorkspaceFileSource::Container
                    | WorkspaceFileSource::Workspace
                    | WorkspaceFileSource::Local => false,
                }
            {
                matching.push((id, item_id, access));
            }
        }
    }
    matching
}

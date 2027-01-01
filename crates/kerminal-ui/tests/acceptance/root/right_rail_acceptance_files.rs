//! Right-rail SFTP fixture actions routed through the mounted production FilesPane.
//!
//! @author kongweiguang

use gpui_kit::{Context, Entity, Window};
use kerminal_application::{
    preferences::settings::ToolRailToolId,
    sessions::UiSessionBinding,
    workspace::{WorkspaceSessionTab, WorkspaceTargetRef},
};
use kerminal_domain::{
    files::{FileEndpoint, RemotePath},
    identity::{HostId, TabId},
};

use crate::features::files::FilesPane;

use super::{RootConfirmationOwner, RootView};

/// Accept and read back the fixed host identity, accurately determine the number of documents, stabilize the internal ID, and manage active/staged states.
///
/// @author kongweiguang
pub type RightRailFileTabState = (TabId, usize, TabId, bool, bool);

/// This is only used for native acceptance checks to compare identities and layout receipts. It does not increase the refresh count or generate a second status during production runtime.
#[derive(Clone, Debug)]
pub struct RightRailSidebarState {
    pub collapsed: bool,
    pub terminal_columns: u16,
    pub palette_generation: u64,
    pub palette_ready: bool,
    pub layout_pending: bool,
    pub layout_failed: bool,
    pub files_entity: Option<gpui_kit::EntityId>,
    pub tool_entity: Option<gpui_kit::EntityId>,
    pub binding: UiSessionBinding,
}

impl RootView {
    /// Read-back the actual terminal grid and the retained SFTP Entity; compare the layout after waiting for the topic reply, to avoid mixing asynchronous frames with those related to the topic.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_sidebar_state(
        &self,
        host_id: &HostId,
    ) -> Result<Option<RightRailSidebarState>, String> {
        let Some(binding) = self.right_rail_acceptance_fixture_binding(host_id)? else {
            return Ok(None);
        };
        let Some(terminal) = self.terminal_snapshot_for_binding(&binding) else {
            return Ok(None);
        };
        Ok(Some(RightRailSidebarState {
            collapsed: self.host_sidebar_collapsed,
            terminal_columns: terminal.size.columns(),
            palette_generation: self.palette_update_generation,
            palette_ready: !self.palette_update_running
                && self.pending_palette_update.is_none()
                && terminal.palette == self.current_terminal_palette(),
            layout_pending: self.workbench_layout_intent.is_some(),
            layout_failed: self.workbench_layout_save_error.is_some(),
            files_entity: self.sftp_panel.as_ref().map(Entity::entity_id),
            tool_entity: match self.right_rail_acceptance_active_tool() {
                Some(ToolRailToolId::AgentLauncher) => {
                    self.agents_panel.as_ref().map(Entity::entity_id)
                }
                Some(ToolRailToolId::Sftp) => self.sftp_panel.as_ref().map(Entity::entity_id),
                Some(ToolRailToolId::Snippets) => {
                    self.commands_view.as_ref().map(Entity::entity_id)
                }
                Some(ToolRailToolId::Logs) => self.logs_view.as_ref().map(Entity::entity_id),
                Some(tool) => self
                    .right_rail_acceptance_operations_view(tool)
                    .as_ref()
                    .map(Entity::entity_id),
                None => None,
            },
            binding,
        }))
    }

    /// It is necessary to distinguish between the natural sampling of the System and the lifecycle changes caused by the layout. During the reading process, the original target and data must still be retained.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_system_lifecycle(
        &self,
        host_id: &HostId,
        cx: &Context<Self>,
    ) -> Result<(u64, u64, u64), String> {
        self.right_rail_acceptance_operations_view(ToolRailToolId::System)
            .ok_or_else(|| "System 验收视图不可用".to_owned())?
            .read(cx)
            .right_rail_acceptance_server_lifecycle(host_id)
    }

    /// Before mounting the file panel, verify the actual terminal directory to ensure that the first SFTP read operation is also limited within the fixture.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_follow_terminal_snapshot(
        &self,
        host_id: &HostId,
    ) -> Result<Option<(UiSessionBinding, Option<String>)>, String> {
        let Some(binding) = self.right_rail_acceptance_fixture_binding(host_id)? else {
            return Ok(None);
        };
        let Some(pane_id) = self.workspace_runtime.pane_for_session(&binding.session_id) else {
            return Ok(None);
        };
        let Some(pane) = self.workspace_runtime.pane(pane_id) else {
            return Ok(None);
        };
        Ok(Some((
            binding,
            pane.current_working_directory.as_deref().map(str::to_owned),
        )))
    }

    /// At the same time, the read-back activity checks the SSH identity, the actual OSC7 directory, and the panel switches to prevent the startup directory from falling back and impersonating the terminal for reporting.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_follow_snapshot(
        &self,
        host_id: &HostId,
        cx: &Context<Self>,
    ) -> Result<Option<(UiSessionBinding, Option<String>, Option<String>, bool)>, String> {
        let Some((binding, cwd)) = self.right_rail_acceptance_follow_terminal_snapshot(host_id)?
        else {
            return Ok(None);
        };
        let Some(files) = self.right_rail_acceptance_fixture_sftp_panel(host_id)? else {
            return Ok(None);
        };
        let files = files.read(cx);
        let target = match files.right_rail_acceptance_follow_target() {
            Some(FileEndpoint::Remote {
                host_id: actual,
                path,
            }) if actual == host_id => Some(path.as_str().to_owned()),
            Some(_) => return Err("SFTP 跟随目标不属于当前 fixture 主机".to_owned()),
            None => None,
        };
        Ok(Some((
            binding,
            cwd,
            target,
            files.right_rail_acceptance_follow_enabled(),
        )))
    }

    /// It only reflects the refresh status of the right rail of the current fixture, without changing the directory or replacing the production button events.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_sftp_refresh_snapshot(
        &self,
        host_id: &HostId,
        directory: &str,
        cx: &Context<Self>,
    ) -> Result<Option<(bool, usize, bool, u64)>, String> {
        let Some(files) = self.right_rail_acceptance_fixture_sftp_panel(host_id)? else {
            return Ok(None);
        };
        files
            .read(cx)
            .right_rail_acceptance_refresh_snapshot(host_id, directory)
    }

    /// Read-only verification indicates that the selected option on the fixture panel has been successfully applied to the target row.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_sftp_file_selected(
        &self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        let Some(files) = self.right_rail_acceptance_fixture_sftp_panel(host_id)? else {
            return Ok(false);
        };
        if self.root_confirmation_owner.is_some() {
            return Ok(false);
        }
        files
            .read(cx)
            .right_rail_acceptance_file_selected(host_id, directory, name)
    }

    /// It can only be opened from the current fixture’s terminal or its file tab’s FilesPane. Continuous browsing also requires using the same host device.
    ///
    /// @author kongweiguang
    pub fn open_right_rail_acceptance_sftp_file(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let Some(files) = self.right_rail_acceptance_fixture_sftp_panel(host_id)? else {
            return Ok(false);
        };
        if self.root_confirmation_owner.is_some() {
            return Ok(false);
        }
        files.update(cx, |pane, pane_cx| {
            pane.right_rail_acceptance_open_file(host_id, directory, name, pane_cx)
        })
    }

    /// Both the description and editing processes are verified against precise endpoints. Stable host and internal document identities are returned, without using location indexes as IDs.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_file_tab_state(
        &self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &Context<Self>,
    ) -> Result<Option<RightRailFileTabState>, String> {
        let endpoint = acceptance_file_endpoint(host_id, directory, name)?;
        let Some(controller) = self.workspace_controller.as_ref() else {
            return Ok(None);
        };
        let snapshot = controller.snapshot();
        let mut matching = Vec::new();
        for tab in &snapshot.terminal_tabs {
            let WorkspaceSessionTab::FileWorkspace {
                id,
                target: WorkspaceTargetRef::Ssh { host_id: actual },
                state,
                ..
            } = tab
            else {
                continue;
            };
            if actual != host_id {
                continue;
            }
            for item in &state.items {
                if let kerminal_application::workspace::FileWorkspaceItem::Document {
                    id: item_id,
                    path,
                    ..
                } = item
                    && endpoint
                        .remote_path()
                        .is_some_and(|expected| expected.as_str() == path)
                {
                    matching.push((
                        id.clone(),
                        item_id.clone(),
                        state.active_item_id.as_ref() == Some(item_id),
                    ));
                }
            }
        }
        let Some((tab_id, item_id, item_active)) = matching.first().cloned() else {
            return Ok(None);
        };
        let Some(editor) = self.file_editor_workspace.as_ref() else {
            return Err("The file editor is unavailable".to_owned());
        };
        let projection = editor.read(cx).workspace_projection();
        let tabs = projection
            .tabs
            .iter()
            .filter(|tab| tab.endpoint == endpoint)
            .collect::<Vec<_>>();
        if tabs.len() > 1 {
            return Err("Fixture endpoint has duplicate editor buffers".into());
        }
        let Some(tab) = tabs.first().filter(|tab| !tab.loading) else {
            return Ok(None);
        };
        Ok(Some((
            tab_id.clone(),
            matching.len(),
            item_id,
            snapshot.active_tab_id.as_ref() == Some(&tab_id)
                && item_active
                && tab.active
                && matches!(self.center_panel, super::CenterPanel::Editor),
            tab.dirty,
        )))
    }

    /// Finally, when the document is closed, one can only return to the same host's real directory. It is not possible to pretend to be successful using a terminal or sharing platform.
    /// @author kongweiguang
    pub fn right_rail_acceptance_file_directory_selected(&self, owner: &TabId) -> bool {
        self.workspace_controller.as_ref().is_some_and(|controller| {
            let snapshot = controller.snapshot();
            snapshot.active_tab_id.as_ref() == Some(owner)
                && matches!(self.center_panel, super::CenterPanel::Editor)
                && snapshot.terminal_tabs.iter().any(|tab| matches!(tab,
                    WorkspaceSessionTab::FileWorkspace { id, state, .. }
                    if id == owner && matches!(state.active_item(), Some(kerminal_application::workspace::FileWorkspaceItem::Directory { .. }))
                        && !state.items.iter().any(|item| matches!(item, kerminal_application::workspace::FileWorkspaceItem::Document { .. }))
                ))
        })
    }

    /// Check the order of internal documents within the same host, and do not consider dragging the top-level of each file as the target for the file workspace.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_file_tabs_adjacent(
        &self,
        host_id: &HostId,
        directory: &str,
        left_name: &str,
        right_name: &str,
    ) -> Result<bool, String> {
        let left = acceptance_file_endpoint(host_id, directory, left_name)?;
        let right = acceptance_file_endpoint(host_id, directory, right_name)?;
        let Some(controller) = self.workspace_controller.as_ref() else {
            return Ok(false);
        };
        for tab in &controller.snapshot().terminal_tabs {
            let WorkspaceSessionTab::FileWorkspace {
                target: WorkspaceTargetRef::Ssh { host_id: actual },
                state,
                ..
            } = tab
            else {
                continue;
            };
            if actual != host_id {
                continue;
            }
            let position = |endpoint: &FileEndpoint| {
                state.items.iter().position(|item| {
                matches!(item, kerminal_application::workspace::FileWorkspaceItem::Document { path, .. }
                    if endpoint.remote_path().is_some_and(|expected| expected.as_str() == path))
            })
            };
            if position(&left)
                .zip(position(&right))
                .is_some_and(|(left, right)| left + 1 == right)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The terminal will only be considered as having been shut down and effective after the snapshot is still selected for the original terminal, and the center indeed displays the terminal.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_terminal_tab_selected(&self, tab_id: &TabId) -> bool {
        self.workspace_controller
            .as_ref()
            .is_some_and(|controller| {
                let snapshot = controller.snapshot();
                snapshot.active_tab_id.as_ref() == Some(tab_id)
                    && matches!(self.center_panel, super::CenterPanel::Terminal)
                    && snapshot.terminal_tabs.iter().any(|tab| {
                        tab.id() == tab_id && matches!(tab, WorkspaceSessionTab::Terminal { .. })
                    })
            })
    }

    /// Real SFTP pre-checking is only initiated when the current SSH terminal is available. The results are reported asynchronously via production connection events.
    ///
    /// @author kongweiguang
    pub fn request_right_rail_acceptance_sftp_workspace_tab(
        &mut self,
        host_id: &HostId,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        if self
            .right_rail_acceptance_fixture_binding(host_id)?
            .is_none()
            || self.root_confirmation_owner.is_some()
        {
            return Ok(false);
        }
        let Some(panel) = self.connections_panel.clone() else {
            return Err("The fixture connections panel is unavailable".to_owned());
        };
        panel.update(cx, |panel, cx| {
            panel.request_create_sftp_transfer_tab_host(host_id, cx)
        });
        Ok(true)
    }

    /// This fixture records the existing transmission tag identities of the host, enabling identification of newly created unique tags after asynchronous pre-checking is completed.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_sftp_workspace_tab_ids(&self, host_id: &HostId) -> Vec<TabId> {
        self.workspace_controller
            .as_ref()
            .map(|controller| {
                controller
                    .snapshot()
                    .terminal_tabs
                    .iter()
                    .filter_map(|tab| match tab {
                        WorkspaceSessionTab::SftpTransfer {
                            id,
                            right_host_id: Some(candidate),
                            ..
                        } if candidate == host_id => Some(id.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// In the transmission process, it is necessary for the snapshot, independent FilesPane, and central page to be hit simultaneously. It is not sufficient to only rely on the active TabId.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_sftp_workspace_tab_selected(
        &self,
        host_id: &HostId,
        tab_id: &TabId,
    ) -> bool {
        self.right_rail_acceptance_sftp_workspace_tab_ids(host_id)
            .contains(tab_id)
            && self
                .workspace_controller
                .as_ref()
                .is_some_and(|controller| {
                    controller.snapshot().active_tab_id.as_ref() == Some(tab_id)
                })
            && matches!(self.center_panel, super::CenterPanel::Files)
            && matches!(
                &self.files_workspace_selection,
                super::workspace_files::FilesWorkspaceSelection::TransferTab(selected) if selected == tab_id
            )
            && self.workspace_files.files_pane(tab_id).is_some()
            && matches!(
                self.workspace_files.restore_state(tab_id),
                Some(super::workspace_files::WorkspaceFileRestoreState::Ready)
            )
    }

    /// While reading-back, also check the navigation description and editor buffer. It cannot be determined as completed just because one of the projections disappears.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_file_closed(
        &self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        let endpoint = acceptance_file_endpoint(host_id, directory, name)?;
        let Some(controller) = self.workspace_controller.as_ref() else {
            return Ok(false);
        };
        let nav_present = controller.snapshot().terminal_tabs.iter().any(|tab| {
            matches!(tab, WorkspaceSessionTab::FileWorkspace {
                target: WorkspaceTargetRef::Ssh { host_id: candidate }, state, ..
            } if candidate == host_id && state.items.iter().any(|item| {
                matches!(item, kerminal_application::workspace::FileWorkspaceItem::Document { path, .. }
                    if endpoint.remote_path().is_some_and(|expected| expected.as_str() == path))
            }))
        });
        let editor_present = self.file_editor_workspace.as_ref().is_some_and(|editor| {
            editor
                .read(cx)
                .workspace_projection()
                .tabs
                .iter()
                .any(|tab| tab.endpoint == endpoint)
        });
        Ok(!nav_present && !editor_present)
    }

    /// The failure evidence only records the gate category, without expanding the persistent documentation. It distinguishes between actual shutdowns and unknown issues reported via disk, and does not bypass the recovery process.
    /// @author kongweiguang
    pub fn right_rail_acceptance_file_navigation_diagnostic(&self) -> serde_json::Value {
        use crate::features::workspace_controller::WorkspacePersistenceState;

        let state = self.workspace_controller.as_ref().map(|controller| {
            match controller.persistence_state() {
                WorkspacePersistenceState::Clean => "clean",
                WorkspacePersistenceState::Dirty => "dirty",
                WorkspacePersistenceState::Saving { .. } => "saving",
                WorkspacePersistenceState::Conflict { .. } => "conflict",
                WorkspacePersistenceState::OutcomeUnknown { .. } => "outcomeUnknown",
                WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. } => {
                    "readbackConfirmedUncommitted"
                }
                WorkspacePersistenceState::Failed => "failed",
            }
        });
        serde_json::json!({
            "persistenceState": state,
            "editorSyncPending": self.editor_navigation_sync_pending,
            "resourcePending": self.workspace_controller.as_ref().is_some_and(|controller| controller.pending_resource_operation().is_some()),
        })
    }

    /// The editor is capable of accurately reading the status of fixture files. Any failures or files marked as “read-only” cannot be treated as editable.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_file_ready(
        &self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        expected: &str,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        let endpoint = acceptance_file_endpoint(host_id, directory, name)?;
        let Some((_, count, _, active, _)) =
            self.right_rail_acceptance_file_tab_state(host_id, directory, name, cx)?
        else {
            return Ok(false);
        };
        Ok(count == 1
            && active
            && self.file_editor_workspace.as_ref().is_some_and(|editor| {
                editor
                    .read(cx)
                    .right_rail_acceptance_file_ready(&endpoint, expected, cx)
            }))
    }

    /// The revision must be a unique, active file, and it must match the actual data retrieved from the remote server. Avoid accepting any receipts with other tags.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_file_revision_matches(
        &self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        revision: &kerminal_domain::files::FileRevision,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        let endpoint = acceptance_file_endpoint(host_id, directory, name)?;
        let Some((_, count, _, active, dirty)) =
            self.right_rail_acceptance_file_tab_state(host_id, directory, name, cx)?
        else {
            return Ok(false);
        };
        Ok(count == 1
            && active
            && !dirty
            && self.root_confirmation_owner.is_none()
            && self.file_editor_workspace.as_ref().is_some_and(|editor| {
                editor
                    .read(cx)
                    .right_rail_acceptance_file_revision_matches(&endpoint, revision)
            }))
    }

    /// Only conflicts and overwrites held by the target activity file are accepted. After cancellation, the text and dirty state must remain intact.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_file_conflict(
        &self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        expected: &str,
        reload_confirmation: bool,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        let endpoint = acceptance_file_endpoint(host_id, directory, name)?;
        let Some((_, count, _, active, dirty)) =
            self.right_rail_acceptance_file_tab_state(host_id, directory, name, cx)?
        else {
            return Ok(false);
        };
        let owner_matches = if reload_confirmation {
            self.root_confirmation_owner == Some(RootConfirmationOwner::Editor)
        } else {
            self.root_confirmation_owner.is_none()
        };
        Ok(count == 1
            && active
            && dirty
            && owner_matches
            && self.file_editor_workspace.as_ref().is_some_and(|editor| {
                editor.read(cx).right_rail_acceptance_file_conflict(
                    &endpoint,
                    expected,
                    reload_confirmation,
                    cx,
                )
            }))
    }

    /// The modifications only affect the editing buffer of the current fixture document. No other tags will be saved or modified remotely.
    ///
    /// @author kongweiguang
    pub fn replace_right_rail_acceptance_file_text(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let endpoint = acceptance_file_endpoint(host_id, directory, name)?;
        let Some((_, count, _, active, _)) =
            self.right_rail_acceptance_file_tab_state(host_id, directory, name, cx)?
        else {
            return Ok(false);
        };
        if count != 1 || !active || self.root_confirmation_owner.is_some() {
            return Ok(false);
        }
        let Some(editor) = self.file_editor_workspace.clone() else {
            return Err("The file editor is unavailable".to_owned());
        };
        Ok(editor.update(cx, |editor, cx| {
            editor.right_rail_acceptance_replace_file(&endpoint, text, window, cx)
        }))
    }

    /// Precisely close the internal documents instead of the host. Keep the directory and continue to close the transactions through the actual dirty draft.
    ///
    /// @author kongweiguang
    pub fn request_right_rail_acceptance_file_tab_close(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let Some((tab_id, count, item_id, active, _)) =
            self.right_rail_acceptance_file_tab_state(host_id, directory, name, cx)?
        else {
            return Ok(false);
        };
        if count != 1 || !active || self.root_confirmation_owner.is_some() {
            return Ok(false);
        }
        self.close_host_file_item(&tab_id, &item_id, window, cx);
        Ok(true)
    }

    /// Only cancel the editor confirmation associated with the current fixture file, while keeping the dirty text and navigation tabs intact.
    ///
    /// @author kongweiguang
    pub fn cancel_right_rail_acceptance_file_close(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let Some((_, count, _, active, dirty)) =
            self.right_rail_acceptance_file_tab_state(host_id, directory, name, cx)?
        else {
            return Ok(false);
        };
        if count != 1
            || !active
            || !dirty
            || self.root_confirmation_owner != Some(RootConfirmationOwner::Editor)
        {
            return Ok(false);
        }
        let Some(editor) = self.file_editor_workspace.clone() else {
            return Ok(false);
        };
        editor.update(cx, |workspace, cx| workspace.cancel_root_confirmation(cx));
        Ok(true)
    }

    /// It will only report that the closure confirmation has been triggered when the target still remains an active dirty document, and the Root confirmation layer is still held by the editor.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_file_close_confirmation_ready(
        &self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        let Some((_, count, _, active, dirty)) =
            self.right_rail_acceptance_file_tab_state(host_id, directory, name, cx)?
        else {
            return Ok(false);
        };
        Ok(count == 1
            && active
            && dirty
            && self.root_confirmation_owner == Some(RootConfirmationOwner::Editor)
            && self
                .file_editor_workspace
                .as_ref()
                .is_some_and(|editor| editor.read(cx).root_confirmation_active()))
    }

    /// The active SFTP rail must belong to the current SSH pane or the actual displayed file. It cannot be accessed through the gate using the backend terminal.
    ///
    /// @author kongweiguang
    fn right_rail_acceptance_fixture_sftp_panel(
        &self,
        host_id: &HostId,
    ) -> Result<Option<Entity<FilesPane>>, String> {
        if self.right_rail_acceptance_active_tool() != Some(ToolRailToolId::Sftp) {
            return Err("SFTP 工具不是当前验收面板".to_owned());
        }
        if self.center_panel == super::CenterPanel::Editor {
            match self.active_file_browser_target() {
                Some((
                    FileEndpoint::Remote {
                        host_id: actual, ..
                    },
                    _,
                )) if actual == *host_id => {}
                Some(_) => return Err("活动文件不属于当前 fixture SSH 主机".to_owned()),
                None => return Ok(None),
            }
        } else if self
            .right_rail_acceptance_fixture_binding(host_id)?
            .is_none()
        {
            return Ok(None);
        }
        self.sftp_panel
            .clone()
            .map(Some)
            .ok_or_else(|| "SFTP 文件面板不可用".to_owned())
    }

    /// The popover action can only be performed on the same SFTP FilesPane that currently has a mask set for it.
    ///
    /// @author kongweiguang
    fn right_rail_acceptance_sftp_confirmation_is_owned(&self, files: &Entity<FilesPane>) -> bool {
        self.root_confirmation_owner == Some(RootConfirmationOwner::FileDelete)
            && self
                .root_confirmation_file_pane
                .as_ref()
                .is_some_and(|owner| owner.entity_id() == files.entity_id())
    }

    /// Open the fixture directory through the newly created form. Wait until the Root slot is available again.
    ///
    /// @author kongweiguang
    pub fn open_right_rail_acceptance_sftp_create_directory(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let Some(files) = self.right_rail_acceptance_fixture_sftp_panel(host_id)? else {
            return Ok(false);
        };
        if self.root_confirmation_owner.is_some() {
            return Ok(false);
        }
        files.update(cx, |pane, pane_cx| {
            pane.right_rail_acceptance_open_create_directory(
                host_id, directory, name, window, pane_cx,
            )
        })
    }

    /// You can use the “production selection” and “rename” functions to rename a specific fixture within the directory.
    ///
    /// @author kongweiguang
    pub fn open_right_rail_acceptance_sftp_rename(
        &mut self,
        host_id: &HostId,
        directory: &str,
        source_name: &str,
        destination_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let Some(files) = self.right_rail_acceptance_fixture_sftp_panel(host_id)? else {
            return Ok(false);
        };
        if self.root_confirmation_owner.is_some() {
            return Ok(false);
        }
        files.update(cx, |pane, pane_cx| {
            pane.right_rail_acceptance_open_rename(
                host_id,
                directory,
                source_name,
                destination_name,
                window,
                pane_cx,
            )
        })
    }

    /// Only after verifying the current fixture form twice will the original confirmation mechanism of FilesPane be called, allowing for the execution of create or rename operations.
    ///
    /// @author kongweiguang
    pub fn confirm_right_rail_acceptance_sftp_name_action(
        &mut self,
        host_id: &HostId,
        directory: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let Some(files) = self.right_rail_acceptance_fixture_sftp_panel(host_id)? else {
            return Ok(false);
        };
        if !self.right_rail_acceptance_sftp_confirmation_is_owned(&files) {
            return Ok(false);
        }
        files.update(cx, |pane, pane_cx| {
            pane.right_rail_acceptance_confirm_name_action(host_id, directory, pane_cx)
        })
    }

    /// By enabling the confirmation option for individual selections and deletion states, no remote deletion requests will be sent.
    ///
    /// @author kongweiguang
    pub fn open_right_rail_acceptance_sftp_delete_confirmation(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let Some(files) = self.right_rail_acceptance_fixture_sftp_panel(host_id)? else {
            return Ok(false);
        };
        if self.root_confirmation_owner.is_some() {
            return Ok(false);
        }
        files.update(cx, |pane, pane_cx| {
            pane.right_rail_acceptance_open_delete_confirmation(host_id, directory, name, pane_cx)
        })
    }

    /// Cancel the precise fixture deletion process, confirm the cancellation, and return to the original state of the FilesPane without any side effects.
    ///
    /// @author kongweiguang
    pub fn cancel_right_rail_acceptance_sftp_delete_confirmation(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let Some(files) = self.right_rail_acceptance_fixture_sftp_panel(host_id)? else {
            return Ok(false);
        };
        if !self.right_rail_acceptance_sftp_confirmation_is_owned(&files) {
            return Ok(false);
        }
        files.update(cx, |pane, pane_cx| {
            pane.right_rail_acceptance_cancel_delete_confirmation(host_id, directory, name, pane_cx)
        })
    }

    /// After confirmation, re-check the precise fixture directory. Then, use FilesPane to submit the original deletion use case.
    ///
    /// @author kongweiguang
    pub fn confirm_right_rail_acceptance_sftp_delete(
        &mut self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let Some(files) = self.right_rail_acceptance_fixture_sftp_panel(host_id)? else {
            return Ok(false);
        };
        if !self.right_rail_acceptance_sftp_confirmation_is_owned(&files) {
            return Ok(false);
        }
        files.update(cx, |pane, pane_cx| {
            pane.right_rail_acceptance_confirm_delete(host_id, directory, name, pane_cx)
        })
    }

    /// It will only report as “ready” when the Root modal is released, and the submitted SFTP listing matches the expected status.
    ///
    /// @author kongweiguang
    pub fn right_rail_acceptance_sftp_file_entry_ready(
        &self,
        host_id: &HostId,
        directory: &str,
        name: &str,
        should_exist: bool,
        cx: &Context<Self>,
    ) -> Result<bool, String> {
        let Some(files) = self.right_rail_acceptance_fixture_sftp_panel(host_id)? else {
            return Ok(false);
        };
        if self.root_confirmation_owner.is_some() {
            return Ok(false);
        }
        files.read(cx).right_rail_acceptance_file_entry_ready(
            host_id,
            directory,
            name,
            should_exist,
        )
    }
}

/// The acceptance files must be limited to a single RR-UI item within the fixture directory. It’s not allowed to concatenate strings in any way to exceed the specified limit.
///
/// @author kongweiguang
fn acceptance_file_endpoint(
    host_id: &HostId,
    directory: &str,
    name: &str,
) -> Result<FileEndpoint, String> {
    let suffix = name.strip_prefix("rr-ui-").unwrap_or_default();
    if suffix.is_empty()
        || !suffix
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err("The editor fixture name is invalid".to_owned());
    }
    let directory = RemotePath::parse(directory)
        .map_err(|_| "The editor fixture directory is invalid".to_owned())?;
    let path = directory
        .join_name(name)
        .map_err(|_| "The editor fixture file path is invalid".to_owned())?;
    Ok(FileEndpoint::Remote {
        host_id: host_id.clone(),
        path,
    })
}

//! Leverages lightweight coordination for navigating the Root-side host and managing saved connection events.
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, Context, Entity, PathPromptOptions, Window, component::WindowExt as _,
};
use kerminal_application::{
    AppError, AppResult,
    connections::RdpClientLifecycle,
    platform::external_launch::{ExternalLaunchIntent, ExternalRoutedTarget},
    workspace::{
        WorkspaceMachineStatus, WorkspacePaneMode, WorkspacePinnedContainer, WorkspaceSessionPane,
        WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTargetRef,
    },
};
use kerminal_domain::{
    connections::RemoteProtocol,
    files::{ContainerRuntime, FileEndpoint, RemotePath},
    identity::{HostId, PaneId, TabId},
    operations::{ContainerSummary, ContainerTarget},
    sessions::{
        ContainerSessionTarget, SessionTarget, SshInitialCommand, SshSessionTarget, TerminalSize,
    },
};

use super::workspace_files::{FilesWorkspaceSelection, sftp_transfer_tab_for_host};
use crate::features::connections::{
    ConnectionsEvent, HostFilePickerTarget, HostNavigationEvent, HostSessionProjection,
    HostSessionStatus,
};
use crate::features::files::{FilePaneSide, FilesPane};
use crate::features::operations::ContainerPanelContext;
use crate::features::workspace_controller::{WorkspaceControllerEffect, WorkspacePersistenceState};

use super::workspace_runtime::RuntimePanePhase;
use super::{CenterPanel, RootView, TerminalTargetRequest, WorkspaceTerminalOpenKind};

impl RootView {
    /// The Window State Bridge only retrieves existing navigation entities, preventing the loss of expanded states due to the recreation of entities.
    /// @author kongweiguang
    pub(crate) fn host_navigation_entity(
        &self,
    ) -> Option<Entity<crate::features::connections::HostNavigation>> {
        self.host_navigation.clone()
    }
}

/// SFTP pre-checking allows for cross-outermost connection confirmation, but does not allow for cross-user central pages or tab navigation.
pub(super) struct SftpNavigationRequest {
    pub(super) request_id: String,
    pub(super) navigation_generation: u64,
}

impl SftpNavigationRequest {
    /// At the same time, compare the identity of the operation with that of the central navigation generation; even if the host is the same, it cannot receive the late results from the previous round of requests.
    ///
    /// @author kongweiguang
    pub(super) fn accepts(&self, request_id: &str, navigation_generation: u64) -> bool {
        self.request_id == request_id && self.navigation_generation == navigation_generation
    }
}

/// Regarding the consumption status of pre-check results: Invoices that have been replaced by new requests must be silently discarded, to prevent any potential overwriting of the update status.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SftpNavigationReceiptDisposition {
    Accepted,
    NavigationChanged,
    Superseded,
    Missing,
}

/// For the new host creation in the Single Connection Panel, only the file panel and the side used at the time of initiation can be reused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingSftpHostCreation {
    pub(super) request_id: String,
    pub(super) workbench_tab_id: TabId,
    pub(super) navigation_generation: u64,
    pub(super) saved_host: Option<(HostId, bool)>,
    pub(super) origin: Option<FileSftpOrigin>,
}

/// Only the stable identity of the panel and the selected generation are saved. The actual initiator is not replaced by a global active host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct FileSftpOrigin {
    pub(super) source: FilesWorkspaceSelection,
    pub(super) pane_id: u64,
    pub(super) side: FilePaneSide,
    pub(super) generation: u64,
    pub(super) navigation_generation: u64,
}

/// Only one owner can be selected at a time, but the requests from both sides can be queued independently.
#[derive(Clone, Debug)]
pub(super) struct FileSftpSelectionRequest {
    pub(super) request_id: String,
    pub(super) host_id: HostId,
    pub(super) origin: FileSftpOrigin,
}

/// The request priority is higher than the navigation validation process. Old acknowledgments that were processed earlier cannot be used for new pre-verifications, nor can their visibility status be changed.
///
/// @author kongweiguang
pub(super) fn consume_sftp_navigation_receipt(
    pending: &mut Option<SftpNavigationRequest>,
    latest_request_id: Option<&str>,
    request_id: &str,
    navigation_generation: u64,
) -> SftpNavigationReceiptDisposition {
    if latest_request_id.is_some_and(|latest| latest != request_id)
        || pending
            .as_ref()
            .is_some_and(|current| current.request_id != request_id)
    {
        return SftpNavigationReceiptDisposition::Superseded;
    }
    let Some(current) = pending.take() else {
        return SftpNavigationReceiptDisposition::Missing;
    };
    if current.accepts(request_id, navigation_generation) {
        SftpNavigationReceiptDisposition::Accepted
    } else {
        SftpNavigationReceiptDisposition::NavigationChanged
    }
}

/// After the persistent transfer request is successful, the page redirection only affects whether the results are activated or not. The results created by users should not be discarded.
///
/// @author kongweiguang
pub(super) fn sftp_transfer_tab_activation(
    disposition: SftpNavigationReceiptDisposition,
) -> Option<bool> {
    match disposition {
        SftpNavigationReceiptDisposition::Accepted => Some(true),
        SftpNavigationReceiptDisposition::NavigationChanged => Some(false),
        SftpNavigationReceiptDisposition::Superseded
        | SftpNavigationReceiptDisposition::Missing => None,
    }
}

/// The creation of a new host only starts the automatic pre-check when both the original tag identity and the navigation generation are valid.
///
/// @author kongweiguang
fn sftp_host_creation_source_is_current(
    pending: &PendingSftpHostCreation,
    request_id: &str,
    current_workbench_tab_id: &TabId,
    navigation_generation: u64,
    workbench_selected: bool,
) -> bool {
    pending.request_id == request_id
        && &pending.workbench_tab_id == current_workbench_tab_id
        && pending.navigation_generation == navigation_generation
        && workbench_selected
}

impl RootView {
    /// Retrieve the panel by its original workspace identity. It is not allowed for closed tabs or newly created panels to inherit the previous selection requests.
    ///
    /// @author kongweiguang
    fn file_sftp_origin_pane(&self, origin: &FileSftpOrigin) -> Option<Entity<FilesPane>> {
        let pane = match &origin.source {
            FilesWorkspaceSelection::Workbench => self.files_pane.clone(),
            FilesWorkspaceSelection::TransferTab(tab_id) => self.workspace_files.files_pane(tab_id),
        }?;
        (pane.entity_id().as_u64() == origin.pane_id).then_some(pane)
    }

    /// The reply must belong to the current visible workspace, the original side, and the originally selected generation. Tags opened separately cannot communicate with each other.
    ///
    /// @author kongweiguang
    fn file_sftp_origin_is_current(&self, origin: &FileSftpOrigin, cx: &mut Context<Self>) -> bool {
        self.center_panel == CenterPanel::Files
            && self.surface_navigation_generation == origin.navigation_generation
            && self.files_workspace_selection == origin.source
            && match &origin.source {
                FilesWorkspaceSelection::Workbench => self.shared_sftp_workbench_is_selected(),
                FilesWorkspaceSelection::TransferTab(tab_id) => {
                    self.nonterminal_workspace_tab_is_visible(tab_id)
                }
            }
            && self.file_sftp_origin_pane(origin).is_some_and(|pane| {
                pane.read(cx)
                    .host_selection_is_current(origin.side, origin.generation)
            })
    }

    /// Only accepts selections initiated from the current central view. Sources of selections are not determined based on active terminals or hosts selected in the left sidebar.
    ///
    /// @author kongweiguang
    fn capture_file_sftp_origin(
        &self,
        pane: &Entity<FilesPane>,
        side: FilePaneSide,
        generation: u64,
        cx: &mut Context<Self>,
    ) -> Option<FileSftpOrigin> {
        let origin = FileSftpOrigin {
            source: self.files_workspace_selection.clone(),
            pane_id: pane.entity_id().as_u64(),
            side,
            generation,
            navigation_generation: self.surface_navigation_generation,
        };
        self.file_sftp_origin_is_current(&origin, cx)
            .then_some(origin)
    }

    /// Retain the independent intentions of both generations; new generations on the same side only replace the old targets that are currently in queue or under pre-check.
    ///
    /// @author kongweiguang
    pub(super) fn request_file_sftp_host(
        &mut self,
        pane: &Entity<FilesPane>,
        side: FilePaneSide,
        generation: u64,
        host_id: HostId,
        cx: &mut Context<Self>,
    ) {
        let Some(origin) = self.capture_file_sftp_origin(pane, side, generation, cx) else {
            return;
        };
        self.enqueue_file_sftp_host(origin, host_id, cx);
    }

    /// The connection panel currently only retains the confirmation layer related to external usernames/passwords. Pre-checks are executed in sequence, without canceling any pending requests on the other side.
    ///
    /// @author kongweiguang
    fn enqueue_file_sftp_host(
        &mut self,
        origin: FileSftpOrigin,
        host_id: HostId,
        cx: &mut Context<Self>,
    ) {
        let same_side = |request: &FileSftpSelectionRequest| {
            request.origin.pane_id == origin.pane_id && request.origin.side == origin.side
        };
        if self
            .active_file_sftp_selection
            .as_ref()
            .is_some_and(|request| {
                same_side(request)
                    && request.origin.generation == origin.generation
                    && request.host_id == host_id
            })
            || self.pending_file_sftp_selections.iter().any(|request| {
                same_side(request)
                    && request.origin.generation == origin.generation
                    && request.host_id == host_id
            })
        {
            return;
        }
        self.pending_file_sftp_selections
            .retain(|request| !same_side(request));
        let active_to_cancel = self
            .active_file_sftp_selection
            .as_ref()
            .filter(|request| same_side(request))
            .map(|request| request.request_id.clone());
        self.pending_file_sftp_selections
            .push_back(FileSftpSelectionRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                host_id,
                origin,
            });
        if let Some(request_id) = active_to_cancel
            && let Some(panel) = self.connections_panel.clone()
        {
            panel.update(cx, |panel, cx| panel.cancel_sftp_selection(&request_id, cx));
        }
        self.advance_file_sftp_selections(cx);
    }

    /// The disappeared panels and expired generations will be skipped during team removal, to avoid displaying the connection confirmation dialog box on pages that are opened later.
    ///
    /// @author kongweiguang
    pub(super) fn advance_file_sftp_selections(&mut self, cx: &mut Context<Self>) {
        if self.active_file_sftp_selection.is_some()
            || self.connections_modal_open
            || self.connection_prompt_modal_open
        {
            return;
        }
        while let Some(request) = self.pending_file_sftp_selections.pop_front() {
            if !self.file_sftp_origin_is_current(&request.origin, cx) {
                if let Some(pane) = self.file_sftp_origin_pane(&request.origin) {
                    pane.update(cx, |pane, cx| {
                        pane.cancel_host_selection(
                            request.origin.side,
                            request.origin.generation,
                            cx,
                        )
                    });
                }
                continue;
            }
            let Some(panel) = self.connections_panel.clone() else {
                if let Some(pane) = self.file_sftp_origin_pane(&request.origin) {
                    pane.update(cx, |pane, cx| {
                        pane.fail_host_selection(
                            request.origin.side,
                            request.origin.generation,
                            crate::locale::text(
                                "主机连接服务不可用。",
                                "The host connection service is unavailable.",
                            )
                            .to_string(),
                            cx,
                        )
                    });
                }
                continue;
            };
            self.active_file_sftp_selection = Some(request.clone());
            panel.update(cx, |panel, cx| {
                panel.request_sftp_selection(&request.host_id, request.request_id.clone(), cx);
            });
            return;
        }
    }

    /// The waiting time on both sides is immediately terminated when the page is closed. If the connection process has already begun, the system will still wait for a response from the connection panel before releasing the queue.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_file_sftp_selections(&mut self, cx: &mut Context<Self>) {
        let pending = std::mem::take(&mut self.pending_file_sftp_selections);
        for request in pending {
            if let Some(pane) = self.file_sftp_origin_pane(&request.origin) {
                pane.update(cx, |pane, cx| {
                    pane.cancel_host_selection(request.origin.side, request.origin.generation, cx)
                });
            }
        }
        if let Some(request) = self.active_file_sftp_selection.clone() {
            if let Some(pane) = self.file_sftp_origin_pane(&request.origin) {
                pane.update(cx, |pane, cx| {
                    pane.cancel_host_selection(request.origin.side, request.origin.generation, cx)
                });
            }
            if let Some(panel) = self.connections_panel.clone() {
                panel.update(cx, |panel, cx| {
                    panel.cancel_sftp_selection(&request.request_id, cx)
                });
            } else {
                self.active_file_sftp_selection = None;
            }
        }
    }

    /// Switching or disabling a host tag only cancels the original generation on that side, without interrupting the connection intentions of the other side.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_file_sftp_selection(
        &mut self,
        pane: &Entity<FilesPane>,
        side: FilePaneSide,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let matches = |request: &FileSftpSelectionRequest| {
            request.origin.pane_id == pane.entity_id().as_u64()
                && request.origin.side == side
                && request.origin.generation == generation
        };
        self.pending_file_sftp_selections
            .retain(|request| !matches(request));
        if let Some(request_id) = self
            .active_file_sftp_selection
            .as_ref()
            .filter(|request| matches(request))
            .map(|request| request.request_id.clone())
            && let Some(panel) = self.connections_panel.clone()
        {
            panel.update(cx, |panel, cx| panel.cancel_sftp_selection(&request_id, cx));
        }
    }

    /// Only those transfer requests that have been confirmed to be disabled are removed. Disabling tags does not interrupt the operation of other panels or functions.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_file_sftp_selections_for_tab(
        &mut self,
        tab_id: &TabId,
        cx: &mut Context<Self>,
    ) {
        let belongs_to_tab = |request: &FileSftpSelectionRequest| matches!(&request.origin.source, FilesWorkspaceSelection::TransferTab(id) if id == tab_id);
        let mut cancelled = Vec::new();
        self.pending_file_sftp_selections.retain(|request| {
            if belongs_to_tab(request) {
                cancelled.push(request.clone());
                false
            } else {
                true
            }
        });
        if let Some(request) = self
            .active_file_sftp_selection
            .as_ref()
            .filter(|request| belongs_to_tab(request))
            .cloned()
        {
            cancelled.push(request.clone());
            if let Some(panel) = self.connections_panel.clone() {
                panel.update(cx, |panel, cx| {
                    panel.cancel_sftp_selection(&request.request_id, cx)
                });
            } else {
                self.active_file_sftp_selection = None;
            }
        }
        for request in cancelled {
            if let Some(pane) = self.file_sftp_origin_pane(&request.origin) {
                pane.update(cx, |pane, cx| {
                    pane.cancel_host_selection(request.origin.side, request.origin.generation, cx)
                });
            }
        }
    }

    /// Quickly open the connection with the context host, only updating the left-side selection and
    /// operational targets. Keep the current central workspace intact. If the target becomes
    /// invalid, do not open an empty connection page; expand the sidebar to make any real
    /// selections or error feedback visible.
    ///
    /// @author kongweiguang
    pub(super) fn reveal_host_in_navigation(
        &mut self,
        host_id: &HostId,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(navigation) = self.host_navigation.clone() else {
            self.status = Some(crate::locale::text(
                "主机导航尚未就绪，未能选择该主机。",
                "Host navigation is unavailable, so the host was not selected.",
            ));
            cx.notify();
            return false;
        };
        if self.host_sidebar_collapsed {
            self.set_host_sidebar_collapsed(false, cx);
        }
        let selected = navigation.update(cx, |navigation, cx| {
            navigation.select_host_from_external(host_id, cx)
        });
        if !selected {
            self.status = Some(crate::locale::text(
                "主机已不存在，请刷新列表后重试。",
                "This host no longer exists. Refresh the list and try again.",
            ));
            cx.notify();
        }
        selected
    }

    /// When creating a new form, the current file panel and side panel are frozen. Even after
    /// saving and closing the modal window, it is still necessary to verify the identity of the
    /// original workspace. When SFTP is disabled, capturing the source and opening the modal window
    /// is rejected. The panel and the originally selected items are retained, and no entries are
    /// added to the pending list.
    ///
    /// @author kongweiguang
    pub(super) fn begin_create_sftp_host_from_workbench(
        &mut self,
        pane: &Entity<FilesPane>,
        side: FilePaneSide,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .services
            .hosts
            .as_ref()
            .is_some_and(|hosts| !hosts.protocol_enabled(RemoteProtocol::Sftp))
        {
            let message = crate::locale::text(
                "SFTP 已禁用，请先在插件设置中启用。",
                "SFTP is disabled. Enable it in plugin settings first.",
            )
            .to_string();
            self.status = Some(message.clone().into());
            pane.update(cx, |pane, cx| {
                pane.fail_host_selection(side, generation, message, cx)
            });
            cx.notify();
            return false;
        }
        let Some(origin) = self.capture_file_sftp_origin(pane, side, generation, cx) else {
            return false;
        };
        let Some(panel) = self.connections_panel.clone() else {
            self.status = Some(crate::locale::text(
                "主机连接服务尚未配置。",
                "Host connection services are unavailable.",
            ));
            pane.update(cx, |pane, cx| {
                pane.fail_host_selection(
                    side,
                    generation,
                    crate::locale::text(
                        "主机连接服务不可用。",
                        "The host connection service is unavailable.",
                    )
                    .to_string(),
                    cx,
                )
            });
            cx.notify();
            return false;
        };
        if !self.prepare_connection_editor_modal(window, cx) {
            pane.update(cx, |pane, cx| {
                pane.fail_host_selection(
                    side,
                    generation,
                    crate::locale::text(
                        "连接编辑器暂不可用。",
                        "The connection editor is unavailable.",
                    )
                    .to_string(),
                    cx,
                )
            });
            return false;
        }

        // The form only replaces those options that have not been submitted on this side. Requests on the other side can be retained and processed after the modal window closes.
        self.pending_file_sftp_selections.retain(|request| {
            request.origin.pane_id != origin.pane_id || request.origin.side != origin.side
        });
        if let Some(request_id) = self
            .active_file_sftp_selection
            .as_ref()
            .filter(|request| {
                request.origin.pane_id == origin.pane_id && request.origin.side == origin.side
            })
            .map(|request| request.request_id.clone())
        {
            panel.update(cx, |panel, cx| panel.cancel_sftp_selection(&request_id, cx));
        }
        self.pending_sftp_navigation = None;
        let request_id = uuid::Uuid::new_v4().to_string();
        let source_tab_id = match &origin.source {
            FilesWorkspaceSelection::Workbench => self.sftp_workbench_tab_id.clone(),
            FilesWorkspaceSelection::TransferTab(tab_id) => tab_id.clone(),
        };
        self.pending_sftp_host_creation = Some(PendingSftpHostCreation {
            request_id: request_id.clone(),
            workbench_tab_id: source_tab_id,
            navigation_generation: self.surface_navigation_generation,
            saved_host: None,
            origin: Some(origin),
        });
        let started = panel.update(cx, |panel, cx| {
            panel.begin_create_sftp_host(request_id, window, cx)
        });
        if !started {
            self.pending_sftp_host_creation = None;
            self.close_connection_editor_modal(window, cx);
            self.status = Some(crate::locale::text(
                "连接编辑器正在处理其他草稿，暂时无法新建 SFTP 主机。",
                "The connection editor is handling another draft and cannot start an SFTP host yet.",
            ));
            pane.update(cx, |pane, cx| {
                pane.fail_host_selection(
                    side,
                    generation,
                    crate::locale::text(
                        "连接编辑器正忙，请稍后重试。",
                        "The connection editor is busy. Try again shortly.",
                    )
                    .to_string(),
                    cx,
                )
            });
            cx.notify();
        }
        started
    }

    /// When the SSH unit of the SSH host to which the endpoint belongs is disabled, the SFTP
    /// connection remains active, and both SFTP access and transmission must be denied. If the
    /// snapshot navigation is missing, the original SFTP check should still be performed: event
    /// identities may originate from previous versions of the directory, so it is important not to
    /// mistake unsynchronized refreshes for changes in the protocol. This requirement should be
    /// consistent with the "Additional SSH Requirements for SSH Endpoints" setting in MCP
    /// filesTools.
    ///
    /// @author kongweiguang
    fn sftp_endpoint_ssh_disabled(&self, endpoint: &FileEndpoint, cx: &mut Context<Self>) -> bool {
        let Some(host_id) = endpoint.host_id() else {
            return false;
        };
        let Some(host) = self
            .host_navigation
            .as_ref()
            .and_then(|navigation| navigation.read(cx).host_snapshot(host_id))
        else {
            return false;
        };
        host.protocol == RemoteProtocol::Ssh
            && self
                .services
                .hosts
                .as_ref()
                .is_some_and(|hosts| !hosts.protocol_enabled(RemoteProtocol::Ssh))
    }

    /// The receipt and modal observer share the same recovery entry point. The qualification is retained until the modal state is exited; after exiting the modal state, the qualification can be consumed only once.
    ///
    /// @author kongweiguang
    pub(super) fn resume_sftp_host_creation(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_sftp_host_creation.as_ref() else {
            return;
        };
        let Some((host_id, can_open_sftp)) = pending.saved_host.clone() else {
            return;
        };
        let request_id = pending.request_id.clone();
        let origin = pending.origin.clone();
        let source_current = origin
            .as_ref()
            .is_some_and(|origin| self.file_sftp_origin_is_current(origin, cx));
        let current_tab_id = self
            .visible_workspace_tab_id()
            .unwrap_or_else(|| self.sftp_workbench_tab_id.clone());
        if !sftp_host_creation_source_is_current(
            pending,
            &request_id,
            &current_tab_id,
            self.surface_navigation_generation,
            source_current,
        ) {
            if let Some(origin) = origin.as_ref()
                && let Some(pane) = self.file_sftp_origin_pane(origin)
            {
                pane.update(cx, |pane, cx| {
                    pane.cancel_host_selection(origin.side, origin.generation, cx)
                });
            }
            self.pending_sftp_host_creation = None;
            return;
        }
        if self.connections_modal_open || self.connection_prompt_modal_open {
            return;
        }

        self.pending_sftp_host_creation = None;
        if !can_open_sftp {
            self.status = Some(crate::locale::text(
                "主机已保存，但未启用 SFTP；可稍后从主机选择器中打开其他主机。",
                "The host was saved without SFTP enabled. You can choose another host from the picker.",
            ));
            if let Some(origin) = origin.as_ref()
                && let Some(pane) = self.file_sftp_origin_pane(origin)
            {
                pane.update(cx, |pane, cx| {
                    pane.fail_host_selection(
                        origin.side,
                        origin.generation,
                        crate::locale::text(
                            "主机已保存，但未启用 SFTP。",
                            "The host was saved without SFTP enabled.",
                        )
                        .to_string(),
                        cx,
                    )
                });
            }
            cx.notify();
            return;
        }
        if let Some(origin) = origin {
            self.enqueue_file_sftp_host(origin, host_id, cx);
        } else {
            self.status = Some(crate::locale::text(
                "主机已保存，但连接服务已关闭；请从选择器重新打开 SFTP。",
                "The host was saved, but the connection service closed. Reopen SFTP from the picker.",
            ));
            cx.notify();
        }
    }
}

/// The Root module handles connection actions, configuration navigation, and file selection. The selector's feedback is still subject to the constraints of the editor’s generation.
///
/// The return value is used by the Root event bridge to maintain the existing distribution contract. Late sharing attempts will be rejected, while successful independent transmissions can be recorded in the background.
///
/// @author kongweiguang
pub(super) fn handle_connections_event(
    root: &mut RootView,
    event: &ConnectionsEvent,
    window: &mut Window,
    cx: &mut Context<RootView>,
) -> bool {
    match event {
        ConnectionsEvent::OpenProfileSettings => {
            if root.connections_modal_open
                && !root.connections_modal_suspended_for_preferences
                && !root.connection_prompt_modal_open
                && root.root_confirmation_owner.is_none()
            {
                root.connections_modal_suspended_for_preferences = true;
                root.open_preferences_tab(window, cx);
                root.preferences_panel.update(cx, |panel, cx| {
                    panel.set_return_to_host_editor(true, cx);
                    panel.show_profiles(cx);
                });
            }
            true
        }
        ConnectionsEvent::PickHostFile { generation, target } => {
            let Some(panel) = root.connections_panel.clone() else {
                return true;
            };
            let generation = *generation;
            let target = *target;
            let window_handle = window.window_handle();
            let selected_paths = cx.prompt_for_paths(host_file_picker_options(target));
            cx.spawn(async move |_, cx| {
                let selection = selected_paths.await;
                let _ = cx.update_window(window_handle, move |_, window, app| {
                    panel.update(app, |panel, cx| match selection {
                        Ok(Ok(Some(paths))) => {
                            let path = paths.into_iter().next();
                            panel.set_host_file_path(generation, target, path, window, cx);
                        }
                        Ok(Ok(None)) => {
                            panel.set_host_file_path(generation, target, None, window, cx);
                        }
                        Ok(Err(_)) => {
                            panel.set_host_file_picker_error(
                                generation,
                                target,
                                crate::locale::text(
                                    "系统文件选择器暂不可用，请检查桌面文件选择服务。",
                                    "The system file picker is unavailable. Check the desktop file picker service.",
                                ).to_string(),
                                cx,
                            );
                        }
                        Err(_) => {
                            panel.set_host_file_picker_error(
                                generation,
                                target,
                                crate::locale::text(
                                    "文件选择未能完成，请重试。",
                                    "File selection did not complete. Try again.",
                                ).to_string(),
                                cx,
                            );
                        }
                    });
                });
            })
            .detach();
            true
        }
        ConnectionsEvent::HostSelected { host_id } => {
            root.group_rename_return_surface = None;
            root.selected_host_id = Some(host_id.clone());
            root.selected_plugin_host_id = None;
            root.refresh_operations_panel_targets(cx);
            cx.notify();
            true
        }
        ConnectionsEvent::HostSaved { host_id } => {
            root.group_rename_return_surface = None;
            root.selected_host_id = Some(host_id.clone());
            root.selected_plugin_host_id = None;
            root.refresh_operations_panel_targets(cx);
            if let Some(navigation) = root.host_navigation.clone() {
                navigation.update(cx, |navigation, cx| {
                    navigation.select_saved_host(host_id.clone(), cx)
                });
            }
            cx.emit(super::RootViewEvent::HostDirectoryCommitted);
            cx.notify();
            true
        }
        ConnectionsEvent::PluginHostSaved { host_id } => {
            root.group_rename_return_surface = None;
            root.selected_host_id = None;
            root.selected_plugin_host_id = Some(host_id.clone());
            root.refresh_operations_panel_targets(cx);
            if let Some(navigation) = root.host_navigation.clone() {
                navigation.update(cx, |navigation, cx| {
                    navigation.select_saved_plugin_host(host_id.clone(), cx);
                });
            }
            cx.emit(super::RootViewEvent::HostDirectoryCommitted);
            cx.notify();
            true
        }
        ConnectionsEvent::LocalProfileSaved { profile_id } => {
            root.group_rename_return_surface = None;
            root.selected_host_id = None;
            root.selected_plugin_host_id = None;
            root.refresh_operations_panel_targets(cx);
            if let Some(navigation) = root.host_navigation.clone() {
                navigation.update(cx, |navigation, cx| {
                    navigation.select_saved_profile(profile_id.clone(), cx)
                });
            }
            cx.emit(super::RootViewEvent::HostDirectoryCommitted);
            cx.notify();
            true
        }
        ConnectionsEvent::ConnectRequested {
            host_id,
            target,
            intent_id,
        } => {
            // Both the navigation and panel may capture old targets before the directory is refreshed. Enable the view by pressing “Freeze” before creating a session, and then reject it once more.
            if let Some(protocol) = connect_target_protocol(target)
                && root
                    .services
                    .hosts
                    .as_ref()
                    .is_some_and(|hosts| !hosts.protocol_enabled(protocol))
            {
                root.pending_sidebar_container = None;
                root.status = Some(crate::locale::text(
                    "该协议已禁用，无法创建连接。",
                    "This protocol is disabled; no connection was created.",
                ));
                cx.notify();
                return true;
            }
            if let Some(intent_id) = intent_id {
                super::sidebar_containers::accept_connection(
                    root, intent_id, host_id, target, window, cx,
                );
            } else {
                root.pending_sidebar_container = None;
                root.create_terminal_for_target(
                    TerminalTargetRequest::ExplicitHost {
                        host_id: host_id.clone(),
                        target: target.clone(),
                    },
                    window,
                    cx,
                );
            }
            true
        }
        ConnectionsEvent::ConnectLocalProfileRequested { profile_id } => {
            // The historical field names still carry the value of the local host ID. These templates are intended for use by terminals that do not have an explicit ID.
            root.selected_host_id = None;
            root.selected_plugin_host_id = None;
            root.refresh_operations_panel_targets(cx);
            root.open_saved_local_host(profile_id, window, cx);
            true
        }
        ConnectionsEvent::CreateSftpTransferTabRequested {
            request_id,
            endpoint,
            initial_local_directory,
            title,
        } => {
            // Independent transfer of tags also requires SFTP capabilities; the SSH endpoint relies
            // on the SSH module. If this option is disabled, the original navigation materials will
            // remain intact, and no backend resources will be created.
            let sftp_disabled = root
                .services
                .hosts
                .as_ref()
                .is_some_and(|hosts| !hosts.protocol_enabled(RemoteProtocol::Sftp));
            let ssh_disabled = root.sftp_endpoint_ssh_disabled(endpoint, cx);
            if sftp_disabled || ssh_disabled {
                root.status = Some(if ssh_disabled {
                    crate::locale::text(
                        "SSH 已禁用，请先在插件设置中启用。",
                        "SSH is disabled. Enable it in plugin settings first.",
                    )
                } else {
                    crate::locale::text(
                        "SFTP 已禁用，请先在插件设置中启用。",
                        "SFTP is disabled. Enable it in plugin settings first.",
                    )
                });
                cx.notify();
                return true;
            }
            let disposition = consume_sftp_navigation_receipt(
                &mut root.pending_sftp_transfer_navigation,
                root.latest_sftp_request_id.as_deref(),
                request_id,
                root.surface_navigation_generation,
            );
            if let Some(should_activate) = sftp_transfer_tab_activation(disposition) {
                let created = create_sftp_transfer_workspace_tab(
                    root,
                    endpoint,
                    title,
                    initial_local_directory.as_deref(),
                    should_activate,
                    window,
                    cx,
                );
                if created && !should_activate {
                    root.status = Some(crate::locale::text(
                        "传输标签已在后台创建，当前页面保持不变。",
                        "The transfer tab was created in the background; the current page stayed open.",
                    ));
                    cx.notify();
                }
            }
            true
        }
        ConnectionsEvent::GroupRenameCancelled => {
            finish_group_rename_return(root, window, cx);
            true
        }
        ConnectionsEvent::GroupRenameSaved => {
            finish_group_rename_return(root, window, cx);
            cx.emit(super::RootViewEvent::HostDirectoryCommitted);
            true
        }
        ConnectionsEvent::HostDeletionDismissed => true,
        ConnectionsEvent::HostDeletionFinished { message }
        | ConnectionsEvent::GroupDeletionFinished { message }
        | ConnectionsEvent::LocalHostDeletionFinished { message } => {
            root.status = Some(message.clone().into());
            if let Some(panel) = root.connections_panel.clone() {
                reconcile_selected_host_with_catalog(root, &panel, cx);
            }
            if let Some(navigation) = root.host_navigation.clone() {
                navigation.update(cx, |navigation, cx| navigation.reload(cx));
            }
            cx.emit(super::RootViewEvent::HostDirectoryCommitted);
            cx.notify();
            true
        }
        ConnectionsEvent::DeletionNotice { message } => {
            root.status = Some(message.clone().into());
            cx.notify();
            true
        }
        ConnectionsEvent::SftpOpenStarted { request_id } => {
            root.latest_sftp_request_id = Some(request_id.clone());
            root.pending_sftp_transfer_navigation = None;
            root.pending_sftp_host_creation = None;
            root.pending_sftp_navigation = Some(SftpNavigationRequest {
                request_id: request_id.clone(),
                navigation_generation: root.surface_navigation_generation,
            });
            true
        }
        ConnectionsEvent::SftpTransferTabOpenStarted { request_id } => {
            root.latest_sftp_request_id = Some(request_id.clone());
            root.pending_sftp_navigation = None;
            root.pending_sftp_host_creation = None;
            root.pending_sftp_transfer_navigation = Some(SftpNavigationRequest {
                request_id: request_id.clone(),
                navigation_generation: root.surface_navigation_generation,
            });
            true
        }
        ConnectionsEvent::SftpHostCreationSaved {
            request_id,
            host_id,
            can_open_sftp,
        } => {
            if let Some(navigation) = root.host_navigation.clone() {
                navigation.update(cx, |navigation, cx| navigation.reload(cx));
            }
            if let Some(pending) = root
                .pending_sftp_host_creation
                .as_mut()
                .filter(|pending| pending.request_id == *request_id)
            {
                pending.saved_host = Some((host_id.clone(), *can_open_sftp));
                root.resume_sftp_host_creation(window, cx);
            }
            true
        }
        ConnectionsEvent::SftpHostCreationCancelled { request_id } => {
            if root
                .pending_sftp_host_creation
                .as_ref()
                .is_some_and(|pending| pending.request_id == *request_id)
                && let Some(pending) = root.pending_sftp_host_creation.take()
                && let Some(origin) = pending.origin
                && let Some(pane) = root.file_sftp_origin_pane(&origin)
            {
                pane.update(cx, |pane, cx| {
                    pane.cancel_host_selection(origin.side, origin.generation, cx)
                });
            }
            true
        }
        ConnectionsEvent::SftpSelectionReady {
            request_id,
            endpoint,
            initial_local_directory,
        } => {
            if !root
                .active_file_sftp_selection
                .as_ref()
                .is_some_and(|request| &request.request_id == request_id)
            {
                return true;
            }
            // The snapshot of the panel pre-check and navigation may come from different refresh
            // points. It’s advisable to recheck the files before actually submitting them. Also,
            // enable the frozen view to prevent the pending receipts from continuing to read the
            // remote directory after SFTP/SSH is disabled.
            let sftp_disabled = root
                .services
                .hosts
                .as_ref()
                .is_some_and(|hosts| !hosts.protocol_enabled(RemoteProtocol::Sftp));
            // When the navigation snapshot is missing, `sftp_endpoint_ssh_disabled` returns false:
            // The event identity may come from directories that were not refreshed in the previous
            // generation. It is important to avoid misinterpreting unsynchronized updates as
            // protocol changes. Therefore, the SFTP single-check semantics are retained.
            let ssh_disabled = root.sftp_endpoint_ssh_disabled(endpoint, cx);
            if sftp_disabled || ssh_disabled {
                let Some(request) = root.active_file_sftp_selection.take() else {
                    return true;
                };
                if let Some(pane) = root.file_sftp_origin_pane(&request.origin) {
                    pane.update(cx, |pane, cx| {
                        pane.cancel_host_selection(
                            request.origin.side,
                            request.origin.generation,
                            cx,
                        )
                    });
                }
                root.status = Some(if ssh_disabled {
                    crate::locale::text(
                        "SSH 已禁用，请先在插件设置中启用。",
                        "SSH is disabled. Enable it in plugin settings first.",
                    )
                } else {
                    crate::locale::text(
                        "SFTP 已禁用，请先在插件设置中启用。",
                        "SFTP is disabled. Enable it in plugin settings first.",
                    )
                });
                cx.notify();
                root.advance_file_sftp_selections(cx);
                return true;
            }
            let Some(request) = root.active_file_sftp_selection.take() else {
                return true;
            };
            let current = root.file_sftp_origin_is_current(&request.origin, cx);
            if let Some(pane) = root.file_sftp_origin_pane(&request.origin) {
                pane.update(cx, |pane, cx| {
                    if current {
                        pane.complete_host_selection(
                            request.origin.side,
                            request.origin.generation,
                            endpoint.clone(),
                            initial_local_directory.clone(),
                            cx,
                        );
                    } else {
                        pane.cancel_host_selection(
                            request.origin.side,
                            request.origin.generation,
                            cx,
                        );
                    }
                });
            }
            root.advance_file_sftp_selections(cx);
            true
        }
        ConnectionsEvent::SftpSelectionFinished {
            request_id,
            message,
            interrupted,
        } => {
            if !root
                .active_file_sftp_selection
                .as_ref()
                .is_some_and(|request| &request.request_id == request_id)
            {
                return true;
            }
            let Some(request) = root.active_file_sftp_selection.take() else {
                return true;
            };
            let current = root.file_sftp_origin_is_current(&request.origin, cx);
            if let Some(pane) = root.file_sftp_origin_pane(&request.origin) {
                pane.update(cx, |pane, cx| {
                    if current && let Some(message) = message {
                        pane.fail_host_selection(
                            request.origin.side,
                            request.origin.generation,
                            message.clone(),
                            cx,
                        );
                    } else {
                        pane.cancel_host_selection(
                            request.origin.side,
                            request.origin.generation,
                            cx,
                        );
                    }
                });
            }
            if *interrupted {
                root.cancel_file_sftp_selections(cx);
            } else {
                root.advance_file_sftp_selections(cx);
            }
            true
        }
        ConnectionsEvent::OpenSftpRequested {
            request_id,
            endpoint,
            initial_local_directory,
        } => {
            // The panel list and navigation may be updated at different times. Before the file
            // workspace is opened, make sure to enable the view and prevent the disabling of SFTP.
            // Additionally, it is necessary to confirm that the SSH unit is still enabled.
            let sftp_disabled = root
                .services
                .hosts
                .as_ref()
                .is_some_and(|hosts| !hosts.protocol_enabled(RemoteProtocol::Sftp));
            let ssh_disabled = root.sftp_endpoint_ssh_disabled(endpoint, cx);
            if sftp_disabled || ssh_disabled {
                root.status = Some(if ssh_disabled {
                    crate::locale::text(
                        "SSH 已禁用，请先在插件设置中启用。",
                        "SSH is disabled. Enable it in plugin settings first.",
                    )
                } else {
                    crate::locale::text(
                        "SFTP 已禁用，请先在插件设置中启用。",
                        "SFTP is disabled. Enable it in plugin settings first.",
                    )
                });
                cx.notify();
                return true;
            }
            let disposition = consume_sftp_navigation_receipt(
                &mut root.pending_sftp_navigation,
                root.latest_sftp_request_id.as_deref(),
                request_id,
                root.surface_navigation_generation,
            );
            if disposition != SftpNavigationReceiptDisposition::Accepted {
                if !matches!(
                    disposition,
                    SftpNavigationReceiptDisposition::Superseded
                        | SftpNavigationReceiptDisposition::Missing
                ) {
                    // Since the pre-check did not create any files for browsing resources, the late results can be safely rejected. There is no need to rebind or cancel any other tasks in the workbench.
                    root.status = Some(crate::locale::text(
                        "已离开原 SFTP 打开流程，当前页面保持不变；可重新选择主机。",
                        "Navigation changed while SFTP was preparing. Select the host again to open it.",
                    ));
                    cx.notify();
                }
                return true;
            }
            let Some(files) = root.files_pane.clone() else {
                root.status = Some(crate::locale::text(
                    "文件服务尚未配置，无法打开 SFTP 工作区。",
                    "File services are unavailable, so the SFTP workspace cannot be opened.",
                ));
                cx.notify();
                return true;
            };
            let endpoint = endpoint.clone();
            let initial_local_directory = initial_local_directory.clone();
            files.update(cx, |pane, cx| {
                pane.open_host_endpoint(endpoint, initial_local_directory, cx);
            });
            root.open_shared_sftp_workbench(window, cx);
            true
        }
        ConnectionsEvent::RdpSessionRequested { host_id, title } => {
            if root
                .services
                .hosts
                .as_ref()
                .is_some_and(|hosts| !hosts.protocol_enabled(RemoteProtocol::Rdp))
                || (!root.services.plugins.host_types().is_empty()
                    && !root.services.plugins.host_type_enabled("rdp"))
            {
                root.status = Some(crate::locale::text(
                    "RDP 已禁用，请先在插件设置中启用。",
                    "RDP is disabled. Enable it in plugin settings first.",
                ));
            } else if root.services.rdp_sessions.is_none() {
                root.status = Some(crate::locale::text(
                    "内置 RDP 服务尚未配置。",
                    "The built-in RDP service is unavailable.",
                ));
            } else {
                let request = crate::plugins::actions::OpenContentTab {
                    content_id: crate::features::rdp::content::RDP_SESSION_CONTENT_ID.into(),
                    title: title.clone(),
                    state_version: 1,
                    state: serde_json::json!({ "host_id": host_id.as_str(), "auto_connect": true }),
                };
                if let Err(error) = root.open_plugin_tab(&request, window, cx) {
                    root.status = Some(error.public_message().to_owned().into());
                }
            }
            cx.notify();
            true
        }
        ConnectionsEvent::RdpLaunchCompleted { receipt, .. } => {
            let message = match receipt.lifecycle {
                RdpClientLifecycle::ManagedProcess => crate::locale::text(
                    "RDP 客户端进程已启动。",
                    "The managed RDP client process has started.",
                ),
                RdpClientLifecycle::DelegatedToSystem => crate::locale::text(
                    "已请求系统打开 RDP 文件；登录状态由外部客户端处理。",
                    "The system was asked to open the RDP file; the external client handles sign-in.",
                ),
            };
            root.status = Some(message);
            cx.notify();
            true
        }
        ConnectionsEvent::RdpStatusChanged { message } => {
            root.status = Some(message.clone().into());
            cx.notify();
            true
        }
        ConnectionsEvent::ExternalTargetReady { target } => {
            handle_external_target(root, target, window, cx)
        }
        ConnectionsEvent::ExternalTargetCancelled { host_id } => {
            root.cancel_external_password_retry(host_id);
            true
        }
    }
}

/// Limit the types of native selectors based on their usage. This includes avoiding selecting executable files as directories, as this could lead to unintended consequences. For example, use RDP sharing directories instead.
///
/// @author kongweiguang
fn host_file_picker_options(target: HostFilePickerTarget) -> PathPromptOptions {
    let (files, directories, prompt) = match target {
        HostFilePickerTarget::PrivateKey => (
            true,
            false,
            crate::locale::text("选择 SSH 私钥", "Select an SSH private key"),
        ),
        HostFilePickerTarget::LocalShell => (
            true,
            false,
            crate::locale::text("选择 Shell 可执行文件", "Select a shell executable"),
        ),
        HostFilePickerTarget::LocalWorkingDirectory => (
            false,
            true,
            crate::locale::text("选择工作目录", "Select a working directory"),
        ),
        HostFilePickerTarget::SftpLocalDirectory => (
            false,
            true,
            crate::locale::text("选择本地传输目录", "Select a local transfer directory"),
        ),
        HostFilePickerTarget::RdpSharedFolder => (
            false,
            true,
            crate::locale::text("选择共享目录", "Select a shared folder"),
        ),
    };
    PathPromptOptions {
        files,
        directories,
        multiple: false,
        prompt: Some(prompt),
    }
}

/// Traffic is directed according to the explicit requirements of external requests. SFTP and SSH terminals are handled by their respective lease owners.
fn handle_external_target(
    root: &mut RootView,
    target: &ExternalRoutedTarget,
    window: &mut Window,
    cx: &mut Context<RootView>,
) -> bool {
    if let Some(handled) = root.resume_external_password_retry(target, window, cx) {
        return handled;
    }
    match &target.intent {
        ExternalLaunchIntent::SftpTransfer { .. } => handle_external_sftp(root, target, window, cx),
        ExternalLaunchIntent::SshTerminal { remote_command } => {
            handle_external_ssh_terminal(root, target, remote_command, window, cx)
        }
    }
}

/// Pass the SFTP target that has undergone password authentication and connection preparation to the file panel. Also, allow the panel to retain the lease independently.
///
/// The lease carried by the connection event is only valid during this transfer period. It will not be assumed that it has taken over the target device until the panel returns a successful response. After successful completion, the shared workspace tab will be explicitly activated.
///
/// @author kongweiguang
fn handle_external_sftp(
    root: &mut RootView,
    target: &ExternalRoutedTarget,
    window: &mut Window,
    cx: &mut Context<RootView>,
) -> bool {
    let ExternalLaunchIntent::SftpTransfer { remote_path, .. } = &target.intent else {
        return show_external_route_error(root, "外部请求的意图与 SFTP 工作区不匹配。", cx);
    };
    if target.identity.protocol != RemoteProtocol::Sftp {
        return show_external_route_error(root, "外部请求的协议与 SFTP 动作不匹配。", cx);
    }
    let path = match RemotePath::parse(remote_path) {
        Ok(path) => path,
        Err(_) => return show_external_route_error(root, "外部 SFTP 路径无效。", cx),
    };
    let endpoint = FileEndpoint::Remote {
        host_id: target.host_id().clone(),
        path,
    };
    let Some(files) = root.files_pane.clone() else {
        return show_external_route_error(root, "文件服务尚未配置，无法打开 SFTP 工作区。", cx);
    };

    match files.update(cx, |pane, cx| {
        pane.open_external_endpoint(endpoint, &target.lease, cx)
    }) {
        Ok(()) => {
            root.open_shared_sftp_workbench(window, cx);
            root.status = None;
            cx.notify();
        }
        Err(error) => {
            root.status = Some(crate::locale::text(
                error.public_message(),
                "The external SFTP workspace could not take ownership of this target.",
            ));
            cx.notify();
        }
    }
    true
}

/// The attempt to display the reasons for the failed external routing process was unsuccessful. Before the failure, no consumer was responsible for managing the lease; therefore, the lease can be released normally during the event’s lifecycle.
fn show_external_route_error(
    root: &mut RootView,
    message: &'static str,
    cx: &mut Context<RootView>,
) -> bool {
    root.status = Some(crate::locale::text(
        message,
        "The external connection request could not be opened.",
    ));
    cx.notify();
    true
}

/// Reserve the argv boundaries for external SSH commands, to prevent untrusted parameters from being combined with the remote shell string.
fn external_ssh_session_target(
    host_id: &HostId,
    remote_command: &[String],
) -> AppResult<SessionTarget> {
    let command = match remote_command.split_first() {
        None => None,
        Some((program, args)) if !program.is_empty() => Some(SshInitialCommand::Process {
            program: program.clone(),
            args: args.to_vec(),
        }),
        Some(_) => return Err(AppError::invalid("外部 SSH 命令缺少可执行程序")),
    };

    Ok(SessionTarget::Ssh(SshSessionTarget {
        host_id: host_id.clone(),
        working_directory: None,
        command,
    }))
}

/// Reserve a temporary working space, and assign the independent lease to the Root Session Owner.
///
/// External commands are only executed in the running state (`SshSessionTarget`). The persistent
/// pane only contains external HostIds, and these IDs are excluded by the save projection
/// mechanism. As a result, the command’s arguments and temporary credentials do not get stored in
/// the workspace v3 file.
fn handle_external_ssh_terminal(
    root: &mut RootView,
    target: &ExternalRoutedTarget,
    remote_command: &[String],
    window: &mut Window,
    cx: &mut Context<RootView>,
) -> bool {
    if target.identity.protocol != RemoteProtocol::Ssh {
        return show_external_route_error(root, "外部请求的协议与 SSH 终端动作不匹配。", cx);
    }
    if root.workspace_controller.is_none() || root.workspace_load_pending {
        return show_external_route_error(root, "工作区尚未就绪，无法安全打开临时终端。", cx);
    }

    let session_target = match external_ssh_session_target(target.host_id(), remote_command) {
        Ok(target) => target,
        Err(error) => {
            root.status = Some(error.public_message().into());
            cx.notify();
            return true;
        }
    };
    let pane_lease = match target.lease.retain() {
        Ok(lease) => lease,
        Err(_) => return show_external_route_error(root, "外部连接租约已失效，未创建终端。", cx),
    };

    let title = external_terminal_title(target);
    let pane = external_ssh_workspace_pane(target.host_id(), &title);
    let reservation = match root.reserve_new_workspace_terminal_tab(
        pane,
        title.clone(),
        TerminalSize::default(),
        true,
        cx,
    ) {
        Ok(reservation) => reservation,
        Err(error) => {
            root.status = Some(error);
            cx.notify();
            return true;
        }
    };

    if root
        .workspace_runtime
        .set_restore_target(&reservation.pane_id, session_target.clone())
        .is_err()
    {
        discard_external_reservation(root, &reservation.pane_id, &reservation.cancellation, cx);
        return show_external_route_error(root, "临时终端目标无法登记，未启动连接。", cx);
    }
    if root
        .workspace_runtime
        .set_open_sftp_after_connect(&reservation.pane_id, target.open_sftp_after_connect)
        .is_err()
    {
        discard_external_reservation(root, &reservation.pane_id, &reservation.cancellation, cx);
        return show_external_route_error(root, "SFTP 后续操作无法登记，未启动连接。", cx);
    }

    let Some(mut snapshot) = root
        .workspace_controller
        .as_ref()
        .map(|controller| controller.snapshot().clone())
    else {
        discard_external_reservation(root, &reservation.pane_id, &reservation.cancellation, cx);
        return show_external_route_error(root, "工作区状态已变化，临时终端未启动。", cx);
    };
    snapshot.terminal_tabs.push(WorkspaceSessionTab::Terminal {
        id: reservation.tab_id.clone(),
        tab_group_id: None,
        title,
        machine_id: target.host_id().as_str().to_owned(),
        layout: reservation.layout.clone(),
    });
    snapshot.terminal_panes.push(reservation.pane.clone());
    snapshot.active_tab_id = Some(reservation.tab_id.clone());
    snapshot.focused_pane_id = Some(reservation.pane_id.clone());
    snapshot.selected_machine_id = Some(target.host_id().as_str().to_owned());

    let synchronized = root
        .workspace_controller
        .as_mut()
        .ok_or_else(|| AppError::conflict("工作区状态已变化"))
        .and_then(|controller| controller.synchronize_snapshot(snapshot));
    if !matches!(
        synchronized,
        Ok(crate::features::workspace_controller::WorkspaceControllerEffect::Changed { .. })
    ) {
        discard_external_reservation(root, &reservation.pane_id, &reservation.cancellation, cx);
        return show_external_route_error(root, "工作区正在处理其它变更，临时终端未启动。", cx);
    }

    root.set_center_panel(CenterPanel::Terminal, window, cx);
    root.refresh_workspace_views(cx);
    root.external_ssh_attempts.insert(
        reservation.pane_id.clone(),
        super::external_auth::ExternalSshAttempt {
            target: target.clone(),
            generation: reservation.generation,
        },
    );
    let opened = root.open_workspace_terminal_pane(
        super::terminal_open::WorkspaceTerminalOpenRequest {
            tab_id: reservation.tab_id,
            pane_id: reservation.pane_id.clone(),
            kind: WorkspaceTerminalOpenKind::Direct(session_target.clone()),
            size: reservation.size,
            lease: Some(pane_lease),
            transient: reservation.transient,
            generation: reservation.generation,
            cancellation: reservation.cancellation.clone(),
        },
        cx,
    );
    match opened {
        Ok(()) => {
            root.status = Some(crate::locale::text(
                "正在连接外部 SSH 主机。",
                "Connecting to the external SSH host.",
            ));
        }
        Err(error) => {
            root.external_ssh_attempts.remove(&reservation.pane_id);
            let _ = root
                .workspace_runtime
                .mark_restore_failed(&reservation.pane_id);
            root.status = Some(error);
        }
    }
    root.persist_workspace_snapshot(cx);
    cx.notify();
    true
}

/// After the first Ready ACK, consume the one-time SFTP intent from external requests, and then attempt to open the file in the workspace independently.
///
/// Once the follow-up process starts, it will not automatically replay due to service failures,
/// expired leases, or SFTP errors during reconnection. The external file panel retains its own
/// lease, and only visible errors are displayed in case of failures, without affecting the already
/// functional SSH panel.
///
/// @author kongweiguang
pub(super) fn open_external_sftp_after_connect(
    root: &mut RootView,
    pane_id: &PaneId,
    session_id: &kerminal_domain::identity::SessionId,
    generation: u64,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    if !root.workspace_restore_is_current(pane_id, generation) {
        return;
    }
    let Some(pane) = root.workspace_runtime.pane(pane_id) else {
        return;
    };
    if pane.phase != super::workspace_runtime::RuntimePanePhase::Ready
        || pane.session_id.as_ref() != Some(session_id)
        || !pane.open_sftp_after_connect
    {
        return;
    }
    let Some(SessionTarget::Ssh(ssh)) = pane.target.as_ref() else {
        return;
    };
    let host_id = ssh.host_id.clone();

    match root.workspace_runtime.take_open_sftp_after_connect(pane_id) {
        Ok(true) => {}
        Ok(false) | Err(_) => {
            root.status = Some(crate::locale::text(
                "终端已连接，但自动 SFTP 意图无法确认已消费。",
                "The terminal connected, but its one-shot SFTP intent could not be consumed.",
            ));
            cx.notify();
            return;
        }
    }

    let Some(files) = root.files_pane.clone() else {
        root.status = Some(crate::locale::text(
            "终端已连接，但文件服务不可用，无法打开 SFTP。",
            "The terminal connected, but file services are unavailable for SFTP.",
        ));
        cx.notify();
        return;
    };
    let Some(lease) = root
        .workspace_runtime
        .pane(pane_id)
        .and_then(|pane| pane.external_lease.as_ref())
        .and_then(|lease| lease.retain().ok())
    else {
        root.status = Some(crate::locale::text(
            "终端已连接，但无法为 SFTP 保留独立连接租约；可手动打开 SFTP。",
            "The terminal connected, but an independent SFTP lease could not be retained; open SFTP manually.",
        ));
        cx.notify();
        return;
    };
    let path = match RemotePath::parse("/") {
        Ok(path) => path,
        Err(_) => {
            root.status = Some(crate::locale::text(
                "终端已连接，但 SFTP 起始路径无效。",
                "The terminal connected, but its SFTP start path is invalid.",
            ));
            cx.notify();
            return;
        }
    };
    let endpoint = FileEndpoint::Remote { host_id, path };
    match files.update(cx, |pane, cx| {
        pane.open_external_endpoint(endpoint, &lease, cx)
    }) {
        Ok(()) => {
            root.open_shared_sftp_workbench(window, cx);
            root.status = None;
        }
        Err(error) => {
            root.status = Some(crate::locale::text(
                error.public_message(),
                "The terminal connected, but its automatic SFTP workspace could not open.",
            ));
        }
    }
    cx.notify();
}
/// The connection panel displays the recognizable name of the external terminal. If there is no alias, then the standardized endpoint hostname will be used.
fn external_terminal_title(target: &ExternalRoutedTarget) -> String {
    target
        .display_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| target.identity.endpoint.host.clone())
}

/// It creates a persistent pane that does not contain credentials, argv, or the working directory. These elements are only retained in the running target.
fn external_ssh_workspace_pane(host_id: &HostId, title: &str) -> WorkspaceSessionPane {
    WorkspaceSessionPane {
        id: PaneId::new(),
        title: title.to_owned(),
        machine_id: host_id.as_str().to_owned(),
        mode: WorkspacePaneMode::Ssh,
        target: Some(WorkspaceTargetRef::Ssh {
            host_id: host_id.clone(),
        }),
        remote_host_id: Some(host_id.clone()),
        container_id: None,
        profile_id: None,
        shell: None,
        args: None,
        cwd: None,
        current_cwd: None,
        env: None,
        remote_command: None,
        tmux_binding: None,
        prompt: String::new(),
        status: WorkspaceMachineStatus::Offline,
        latency_ms: None,
        local_machine_scope: None,
        output_history: None,
    }
}

/// The generation will be canceled and the placeholder in the empty runtime state will be removed only when the session has been created but not yet assigned to the session owner.
fn discard_external_reservation(
    root: &mut RootView,
    pane_id: &PaneId,
    cancellation: &tokio_util::sync::CancellationToken,
    cx: &mut Context<RootView>,
) {
    cancellation.cancel();
    root.cancel_workspace_restore(pane_id);
    let _ = root.workspace_runtime.remove_empty_pane(pane_id);
    root.refresh_workspace_views(cx);
}

/// Create a new tag to save the precise remote identity and the starting directories on both sides. If the local path cannot be serialized, incomplete snapshots will not be written.
///
/// @author kongweiguang
fn create_sftp_transfer_workspace_tab(
    root: &mut RootView,
    endpoint: &FileEndpoint,
    title: &str,
    initial_local_directory: Option<&std::path::Path>,
    should_activate: bool,
    window: &mut Window,
    cx: &mut Context<RootView>,
) -> bool {
    let FileEndpoint::Remote { host_id, path } = endpoint else {
        root.status = Some(crate::locale::text(
            "传输标签需要明确的远端主机。",
            "A transfer tab requires an explicit remote host.",
        ));
        cx.notify();
        return false;
    };
    if host_id.as_str().starts_with("external:") {
        root.status = Some(crate::locale::text(
            "临时外部连接不能保存为可恢复的传输标签。",
            "Temporary external targets cannot be saved as restorable transfer tabs.",
        ));
        cx.notify();
        return false;
    }
    if root.host_shutdown_requested || root.workspace_load_pending {
        root.status = Some(crate::locale::text(
            "工作区正在关闭或读取，暂时无法创建传输标签。",
            "The workspace is loading or shutting down; a transfer tab cannot be created yet.",
        ));
        cx.notify();
        return false;
    }
    let Some(controller) = root.workspace_controller.as_ref() else {
        root.status = Some(crate::locale::text(
            "工作区处于只读恢复状态，无法创建传输标签。",
            "The workspace is in read-only recovery and cannot create a transfer tab.",
        ));
        cx.notify();
        return false;
    };
    if controller.pending_resource_operation().is_some()
        || matches!(
            controller.persistence_state(),
            WorkspacePersistenceState::Conflict { .. }
                | WorkspacePersistenceState::OutcomeUnknown { .. }
                | WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
        )
    {
        root.status = Some(crate::locale::text(
            "工作区有未完成的资源或保存冲突，请先处理后再创建传输标签。",
            "Resolve the pending workspace resource or save conflict before creating a transfer tab.",
        ));
        cx.notify();
        return false;
    }

    let initial_left_path = match initial_local_directory {
        Some(path) => match path.to_str() {
            Some(path) if !path.trim().is_empty() => Some(path.to_owned()),
            Some(_) => None,
            None => {
                root.status = Some(crate::locale::text(
                    "主机的本地起始目录无法保存到工作区标签。",
                    "The host's local start directory cannot be stored in the workspace tab.",
                ));
                cx.notify();
                return false;
            }
        },
        None => None,
    };
    let tab_id = TabId::new();
    let tab = sftp_transfer_tab_for_host(
        tab_id.clone(),
        host_id.clone(),
        initial_left_path,
        path,
        title,
    );
    let mut snapshot = controller.snapshot().clone();
    if snapshot
        .terminal_tabs
        .iter()
        .any(|existing| existing.id() == &tab_id)
    {
        root.status = Some(crate::locale::text(
            "工作区标签身份冲突，未创建传输标签。",
            "A workspace tab identity conflicted; no transfer tab was created.",
        ));
        cx.notify();
        return false;
    }
    snapshot.terminal_tabs.push(tab.clone());
    if should_activate {
        snapshot.active_tab_id = Some(tab_id.clone());
        snapshot.focused_pane_id = None;
        snapshot.selected_machine_id = Some(host_id.as_str().to_owned());
    }

    if !root.workspace_files.register_pending_sftp_transfer_tab(tab) {
        root.status = Some(crate::locale::text(
            "文件工作区尚未就绪或标签身份已存在，未创建传输标签。",
            "The file workspace is not ready or the tab already exists; no transfer tab was created.",
        ));
        cx.notify();
        return false;
    }
    let Some(controller) = root.workspace_controller.as_mut() else {
        root.remove_workspace_file_tab_after_close(&tab_id);
        root.status = Some(crate::locale::text(
            "工作区控制器已关闭，未创建传输标签。",
            "The workspace controller is unavailable; no transfer tab was created.",
        ));
        cx.notify();
        return false;
    };
    if let Err(error) = controller.synchronize_snapshot(snapshot) {
        root.remove_workspace_file_tab_after_close(&tab_id);
        root.status = Some(error.public_message().into());
        cx.notify();
        return false;
    }

    root.refresh_workspace_views(cx);
    if should_activate {
        root.activate_workspace_tab(&tab_id, window, cx);
    }
    root.persist_workspace_snapshot(cx);
    true
}
/// The workspace with the same name will only be restored when the connection page is still the current central page, while the explicit navigation priority will be retained.
///
/// @author kongweiguang
fn group_rename_return_target(
    current_panel: CenterPanel,
    return_panel: Option<CenterPanel>,
) -> Option<CenterPanel> {
    if current_panel == CenterPanel::Connections {
        return_panel
    } else {
        None
    }
}

/// The results of the group editing after saving/canceling are completed. The late receipt will not
/// overwrite the workspace that is switched later. This is a temporary navigation restoration; the
/// original files remain displayed as the source, and the individual transfer pages are not
/// considered as reopening the shared workbench.
///
/// @author kongweiguang
fn finish_group_rename_return(
    root: &mut RootView,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    let return_panel = root.group_rename_return_surface.take();
    let Some(return_panel) = group_rename_return_target(root.center_panel, return_panel) else {
        return;
    };
    if root.center_panel != return_panel {
        let files_selection = root.files_workspace_selection.clone();
        root.set_center_panel(return_panel, window, cx);
        if return_panel == CenterPanel::Files {
            root.files_workspace_selection = files_selection;
        }
    }
}

/// The Root function only allows the creation of containers that are identical to the current SSH pane or file tab host, and whose summaries match those of the event targets.
/// @author kongweiguang
pub(super) fn pin_container_from_operations(
    root: &mut RootView,
    context: Option<&ContainerPanelContext>,
    target: &ContainerTarget,
    container: &ContainerSummary,
    cx: &mut Context<RootView>,
) {
    let context_host_id = match context {
        Some(ContainerPanelContext::Host {
            host_id: Some(host_id),
            ..
        }) => host_id,
        Some(ContainerPanelContext::WorkspaceHost { host_id, .. }) => host_id,
        _ => {
            root.status = Some(crate::locale::text(
                "固定容器需要当前 SSH 主机上下文。",
                "Pinning a container requires the current SSH host context.",
            ));
            cx.notify();
            return;
        }
    };
    let Some(host_id) = target.host_id.as_ref() else {
        root.status = Some(crate::locale::text(
            "只能固定远程 SSH 主机中的容器。",
            "Only containers on a remote SSH host can be pinned.",
        ));
        cx.notify();
        return;
    };
    if host_id != context_host_id || container.target != *target {
        root.status = Some(crate::locale::text(
            "容器目标已变化，未固定。",
            "The container target changed; nothing was pinned.",
        ));
        cx.notify();
        return;
    }
    let Some(navigation) = root.host_navigation.as_ref() else {
        root.status = Some(crate::locale::text(
            "主机导航尚未就绪，未固定容器。",
            "Host navigation is unavailable; the container was not pinned.",
        ));
        cx.notify();
        return;
    };
    let Some(group_id) = navigation.read(cx).ssh_host_group_id(host_id) else {
        root.status = Some(crate::locale::text(
            "SSH 主机已不存在或协议已变化，未固定容器。",
            "The SSH host no longer exists or its protocol changed; the container was not pinned.",
        ));
        cx.notify();
        return;
    };
    let Some(mut snapshot) = root
        .workspace_controller
        .as_ref()
        .map(|controller| controller.snapshot().clone())
    else {
        root.status = Some(crate::locale::text(
            "工作区尚未就绪，未固定容器。",
            "The workspace is not ready; the container was not pinned.",
        ));
        cx.notify();
        return;
    };
    let name = if container.name.trim().is_empty() {
        container.short_id.clone()
    } else {
        container.name.clone()
    };
    let description = match (container.image.trim(), container.status_text.trim()) {
        ("", status) => status.to_owned(),
        (image, "") => image.to_owned(),
        (image, status) => format!("{image} · {status}"),
    };
    let pin = WorkspacePinnedContainer {
        target: target.clone(),
        name,
        description,
        group_id,
    };
    upsert_pinned_container_snapshot(&mut snapshot, pin);
    synchronize_sidebar_snapshot(root, snapshot, cx);
}

/// Repeatedly update the same stable identity, and write the selected status into the snapshot at the same time.
/// @author kongweiguang
fn upsert_pinned_container_snapshot(
    snapshot: &mut WorkspaceSessionSnapshot,
    container: WorkspacePinnedContainer,
) -> bool {
    let stable_id = container.stable_id();
    let changed_pin = match snapshot
        .pinned_containers
        .iter_mut()
        .find(|existing| existing.stable_id() == stable_id)
    {
        Some(existing) => {
            let changed = existing != &container;
            if changed {
                *existing = container;
            }
            changed
        }
        None => {
            snapshot.pinned_containers.push(container);
            true
        }
    };
    let changed_selection = snapshot.selected_machine_id.as_deref() != Some(stable_id.as_str());
    if changed_selection {
        snapshot.selected_machine_id = Some(stable_id);
    }
    changed_pin || changed_selection
}

/// Choose to update only selectedMachineId, without affecting the active tags, focus pane, or any other terminal resources.
/// @author kongweiguang
fn select_pinned_container_snapshot(
    snapshot: &mut WorkspaceSessionSnapshot,
    stable_id: &str,
) -> bool {
    if !snapshot
        .pinned_containers
        .iter()
        .any(|container| container.stable_id() == stable_id)
        || snapshot.selected_machine_id.as_deref() == Some(stable_id)
    {
        return false;
    }
    snapshot.selected_machine_id = Some(stable_id.to_owned());
    true
}

/// When the selected containers are removed, the sidebar selections will be cleared. The difference between pins is calculated by the codec, and this value is used to generate compatible removal markers.
/// @author kongweiguang
fn remove_pinned_container_snapshot(
    snapshot: &mut WorkspaceSessionSnapshot,
    stable_id: &str,
) -> bool {
    let Some(index) = snapshot
        .pinned_containers
        .iter()
        .position(|container| container.stable_id() == stable_id)
    else {
        return false;
    };
    snapshot.pinned_containers.remove(index);
    if snapshot.selected_machine_id.as_deref() == Some(stable_id) {
        snapshot.selected_machine_id = None;
    }
    true
}

/// The navigation options and container pins share the same workspace snapshot storage path.
/// @author kongweiguang
fn synchronize_sidebar_snapshot(
    root: &mut RootView,
    snapshot: WorkspaceSessionSnapshot,
    cx: &mut Context<RootView>,
) -> bool {
    let result = root
        .workspace_controller
        .as_mut()
        .map(|controller| controller.synchronize_snapshot(snapshot));
    match result {
        Some(Ok(WorkspaceControllerEffect::Changed { .. })) => {
            root.refresh_workspace_views(cx);
            root.persist_workspace_snapshot(cx);
            true
        }
        Some(Ok(WorkspaceControllerEffect::Unchanged)) => false,
        Some(Ok(WorkspaceControllerEffect::ResourceOperation(operation))) => {
            root.handle_workspace_resource_operation(operation, cx);
            false
        }
        Some(Err(error)) => {
            root.status = Some(error.public_message().to_owned().into());
            cx.notify();
            false
        }
        None => {
            root.status = Some(crate::locale::text(
                "工作区尚未就绪，请稍后重试。",
                "The workspace is not ready. Try again shortly.",
            ));
            cx.notify();
            false
        }
    }
}

/// Only the sessions of containers that have exactly the same target are reused. For multiple candidates, users need to make their own choices.
/// @author kongweiguang
fn existing_container_session_target(
    root: &RootView,
    requested: &ContainerTarget,
) -> ExistingContainerSessionTarget {
    let Some(controller) = root.workspace_controller.as_ref() else {
        return ExistingContainerSessionTarget::Missing;
    };
    let snapshot = controller.snapshot();
    let candidates = root
        .workspace_runtime
        .panes()
        .filter_map(|(pane_id, pane)| {
            if !matches!(
                session_status_for_phase(pane.phase),
                Some(HostSessionStatus::Ready | HostSessionStatus::Opening)
            ) {
                return None;
            }
            let matches_target = matches!(
                &pane.persisted.target,
                Some(WorkspaceTargetRef::DockerContainer {
                    host_id,
                    container_id,
                    runtime,
                    ..
                }) if Some(host_id) == requested.host_id.as_ref()
                    && container_id == &requested.container_id
                    && *runtime == workspace_container_runtime(requested.runtime)
            );
            if !matches_target
                || pane
                    .persisted
                    .remote_host_id
                    .as_ref()
                    .is_some_and(|host_id| Some(host_id) != requested.host_id.as_ref())
            {
                return None;
            }
            if let Some(target) = pane.target.as_ref() {
                if !runtime_container_target_matches(requested, target) {
                    return None;
                }
            } else if pane.phase == RuntimePanePhase::Ready || pane.session_id.is_some() {
                return None;
            }
            if pane.phase == RuntimePanePhase::Ready && pane.session_id.is_none() {
                return None;
            }
            let tab_contains_pane = snapshot.terminal_tabs.iter().any(|tab| {
                tab.id() == &pane.tab_id
                    && tab
                        .terminal_layout()
                        .is_some_and(|layout| layout.contains_pane(pane_id))
            });
            tab_contains_pane.then(|| (pane.tab_id.clone(), pane_id.clone()))
        })
        .collect();
    select_existing_container_session_target(candidates)
}

/// Convert file/runtime identity once when comparing a persisted container target.
/// @author kongweiguang
fn workspace_container_runtime(
    runtime: ContainerRuntime,
) -> kerminal_application::workspace::WorkspaceContainerRuntime {
    match runtime {
        ContainerRuntime::Docker => {
            kerminal_application::workspace::WorkspaceContainerRuntime::Docker
        }
        ContainerRuntime::Podman => {
            kerminal_application::workspace::WorkspaceContainerRuntime::Podman
        }
    }
}

/// Only the session of running containers with the same HostId, runtime, and complete container ID can be reused when they are opened again.
/// @author kongweiguang
fn runtime_container_target_matches(requested: &ContainerTarget, target: &SessionTarget) -> bool {
    matches!(target, SessionTarget::Container(target)
        if target.host_id == requested.host_id
            && target.runtime == requested.runtime
            && target.container_id == requested.container_id)
}

/// When selecting or removing a fixed container, only the sidebar projection is modified, and the end-to-end connection is saved through the same CAS.
/// @author kongweiguang
fn handle_pinned_container_selection(
    root: &mut RootView,
    stable_id: &str,
    cx: &mut Context<RootView>,
) {
    let Some(mut snapshot) = root
        .workspace_controller
        .as_ref()
        .map(|controller| controller.snapshot().clone())
    else {
        return;
    };
    if select_pinned_container_snapshot(&mut snapshot, stable_id) {
        synchronize_sidebar_snapshot(root, snapshot, cx);
    }
}

/// When a pin disappears from the workspace, the selected items are also cleared. The codec will then record the markers indicating the removal of those items from the old host sidebar.
/// @author kongweiguang
fn handle_pinned_container_removal(
    root: &mut RootView,
    stable_id: &str,
    cx: &mut Context<RootView>,
) {
    let Some(mut snapshot) = root
        .workspace_controller
        .as_ref()
        .map(|controller| controller.snapshot().clone())
    else {
        return;
    };
    if remove_pinned_container_snapshot(&mut snapshot, stable_id) {
        synchronize_sidebar_snapshot(root, snapshot, cx);
    }
}

/// Double-click to reuse the same session with the target container. Otherwise, create a default
/// container shell. All entries are bound to the original SSH HostId. Existing sessions can be
/// directly reused, without interruption of ongoing operations due to recent plugin disables. For
/// new or reopening sessions, it is necessary to ensure that both the SSH and containers units are
/// still enabled before proceeding to the derived terminal.
/// @author kongweiguang
fn open_pinned_container(
    root: &mut RootView,
    stable_id: &str,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    let Some(mut snapshot) = root
        .workspace_controller
        .as_ref()
        .map(|controller| controller.snapshot().clone())
    else {
        return;
    };
    let Some(container) = snapshot
        .pinned_containers
        .iter()
        .find(|container| container.stable_id() == stable_id)
        .cloned()
    else {
        root.refresh_workspace_views(cx);
        return;
    };
    let Some(host_id) = container.target.host_id.clone() else {
        root.status = Some(crate::locale::text(
            "此固定容器没有 SSH 主机目标，无法打开终端。",
            "This pinned container has no SSH host target and cannot be opened.",
        ));
        cx.notify();
        return;
    };
    let existing = existing_container_session_target(root, &container.target);
    // Existing container sessions can be directly reused, and ongoing tasks will not be interrupted
    // due to the recent disabling of plugins. Only when creating or reopening sessions, it is
    // necessary to verify both SSH and container units before initiating the process, to avoid
    // further derivation of remote resources.
    if matches!(&existing, ExistingContainerSessionTarget::Missing) {
        let ssh_disabled = root
            .services
            .hosts
            .as_ref()
            .is_some_and(|hosts| !hosts.protocol_enabled(RemoteProtocol::Ssh));
        // An empty tool directory indicates that no plugins have been injected for testing or
        // offline assemblies. It is treated as enabled. This consistency with freezing views and
        // workspace restoration helps to avoid disabling tools that are already declared as
        // built-in, thereby potentially damaging lightweight assemblies.
        let containers_disabled = !(root.services.plugins.tools().is_empty()
            || root.services.plugins.tool_enabled("containers"));
        if ssh_disabled || containers_disabled {
            root.status = Some(if ssh_disabled {
                crate::locale::text(
                    "SSH 已禁用，请先在插件设置中启用。",
                    "SSH is disabled. Enable it in plugin settings first.",
                )
            } else {
                crate::locale::text(
                    "容器插件已禁用，请先在插件设置中启用。",
                    "The containers plugin is disabled. Enable it in plugin settings first.",
                )
            });
            cx.notify();
            return;
        }
    }
    let Some(navigation) = root.host_navigation.as_ref() else {
        root.status = Some(crate::locale::text(
            "主机导航尚未就绪，无法打开容器终端。",
            "Host navigation is unavailable; the container terminal cannot be opened.",
        ));
        cx.notify();
        return;
    };
    if navigation.read(cx).ssh_host_group_id(&host_id).is_none() {
        root.status = Some(crate::locale::text(
            "SSH 主机已不存在或协议已变化，无法打开容器终端。",
            "The SSH host no longer exists or its protocol changed; the container terminal cannot be opened.",
        ));
        cx.notify();
        return;
    }
    if select_pinned_container_snapshot(&mut snapshot, stable_id) {
        synchronize_sidebar_snapshot(root, snapshot, cx);
    }

    match existing {
        ExistingContainerSessionTarget::Unique { tab_id, pane_id } => {
            activate_container_session_target(root, &tab_id, &pane_id, window, cx);
            return;
        }
        ExistingContainerSessionTarget::Multiple => {
            root.status = Some(crate::locale::text(
                "此容器有多个活动会话，请在工作区中选择目标标签和分屏。",
                "This container has multiple active sessions. Choose the intended tab and pane in the workspace.",
            ));
            cx.notify();
            return;
        }
        ExistingContainerSessionTarget::Missing => {}
    }
    root.create_terminal_for_target(
        TerminalTargetRequest::ExplicitHost {
            host_id: host_id.clone(),
            target: SessionTarget::Container(ContainerSessionTarget {
                host_id: Some(host_id),
                runtime: container.target.runtime,
                container_id: container.target.container_id,
                command: Vec::new(),
            }),
        },
        window,
        cx,
    );
}

/// Routing host and local profile settings are specified explicitly. The container target is bound to the active terminal; no selection or override from the left column is required.
///
/// For the host, only the navigation options are updated, without opening the central details;
/// configuration operations involve explicit actions such as editing, copying, or deleting. When
/// creating/renam ing a shared original workspace, the center no longer opens duplicate connection
/// directories. The local host form uses the editor modal of the ConnectionsPanel; connections and
/// transfers continue to use the existing session path. Each explicit terminal connection intent is
/// prechecked by the connection panel, and an independent session is created. No attempt is made to
/// activate an old tab due to the existence of a pane on the same host. The top workbench and
/// folding routes directly to the existing Root state, without requiring the selection of a host or
/// the creation of terminals first. Newly created events retain an empty group option;
/// backgrounds/ungrouped items reuse the same editor for gate management as grouped items.
/// Expanding the host allows access through freezing the provider, without transitioning to the
/// editor panel that only understands built-in protocols.
/// @author kongweiguang
pub(super) fn handle_host_navigation_event(
    root: &mut RootView,
    event: &HostNavigationEvent,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    // Later operations will be given priority; containers that are still waiting for connections or those that are not ready yet cannot be re-opened.
    root.pending_sidebar_container = None;
    root.cancel_plugin_host_open();
    match event {
        HostNavigationEvent::PluginHostOpenRequested { host_id } => {
            root.open_plugin_host(host_id.clone(), window, cx);
            return;
        }
        HostNavigationEvent::PinnedContainerDetailsRequested { stable_id } => {
            super::sidebar_containers::open_pinned_details(root, stable_id, window, cx);
            return;
        }
        HostNavigationEvent::PinnedContainerFilesRequested { stable_id } => {
            super::sidebar_containers::open_pinned_files(root, stable_id, window, cx);
            return;
        }
        HostNavigationEvent::PinnedContainerSelected { stable_id } => {
            handle_pinned_container_selection(root, stable_id, cx);
            return;
        }
        HostNavigationEvent::PinnedContainerOpenRequested { stable_id } => {
            open_pinned_container(root, stable_id, window, cx);
            return;
        }
        HostNavigationEvent::PinnedContainerRemoveRequested { stable_id } => {
            handle_pinned_container_removal(root, stable_id, cx);
            return;
        }
        _ => {}
    }
    let group_editor_return_panel = if matches!(
        event,
        HostNavigationEvent::CreateGroupRequested
            | HostNavigationEvent::RenameGroupRequested { .. }
    ) {
        Some(
            root.group_rename_return_surface
                .unwrap_or(root.center_panel),
        )
    } else {
        root.group_rename_return_surface = None;
        None
    };
    if group_editor_return_panel.is_some() && root.group_rename_return_surface.is_some() {
        // Ignore repeated triggers during editing to avoid resetting the group draft or overwriting the original workspace return point.
        return;
    }
    match event {
        HostNavigationEvent::OpenSftpWorkbenchRequested => {
            // The navigation buttons will be hidden during the same refresh frame, but shortcut
            // keys, clicks on old frames, or delayed events may still be triggered. Before opening
            // the file resources, check whether the frozen view is enabled. When it is disabled,
            // only the write state is updated, and the central workspace does not switch.
            if root
                .services
                .hosts
                .as_ref()
                .is_some_and(|hosts| !hosts.protocol_enabled(RemoteProtocol::Sftp))
            {
                root.status = Some(crate::locale::text(
                    "SFTP 已禁用，请先在插件设置中启用。",
                    "SFTP is disabled. Enable it in plugin settings first.",
                ));
                cx.notify();
                return;
            }
            root.open_shared_sftp_workbench(window, cx);
            return;
        }
        HostNavigationEvent::LocalProfileConnectRequested { profile_id } => {
            root.open_saved_local_host(profile_id, window, cx);
            return;
        }
        HostNavigationEvent::LocalProfileSelected { .. } => {
            // The directory selection does not trigger the hiding of details, nor does it change the terminal layout or the freezing target of the Agent.
            root.selected_host_id = None;
            root.selected_plugin_host_id = None;
            root.refresh_operations_panel_targets(cx);
            cx.notify();
            return;
        }
        HostNavigationEvent::HostSelected { host_id } => {
            root.selected_host_id = Some(host_id.clone());
            root.selected_plugin_host_id = None;
            root.refresh_operations_panel_targets(cx);
            cx.notify();
            return;
        }
        HostNavigationEvent::PluginHostSelected { host_id } => {
            // The extended selection cannot use the same SSH host as the target for operation and maintenance. Additionally, it cannot reassign existing tasks to this host.
            root.selected_host_id = None;
            root.selected_plugin_host_id = Some(host_id.clone());
            root.refresh_operations_panel_targets(cx);
            cx.notify();
            return;
        }
        HostNavigationEvent::ConnectRequested { .. }
        | HostNavigationEvent::RdpClientOverrideRequested { .. }
        | HostNavigationEvent::OpenSftpRequested { .. } => {}
        HostNavigationEvent::CreateSftpTransferTabRequested { .. }
        | HostNavigationEvent::PluginHostOpenRequested { .. } => {}
        HostNavigationEvent::EditHostRequested { .. }
        | HostNavigationEvent::PluginHostEditRequested { .. }
        | HostNavigationEvent::CopyHostRequested { .. }
        | HostNavigationEvent::CopyHostAsSshRequested { .. }
        | HostNavigationEvent::CreateHostRequested { .. }
        | HostNavigationEvent::CreateLocalProfileRequested { .. }
        | HostNavigationEvent::EditLocalProfileRequested { .. }
        | HostNavigationEvent::CopyLocalProfileRequested { .. } => {
            // Editing the draft only affects the Root workspace. If there are any errors, they will be displayed in the error branch below.
            if root.connections_panel.is_some() && !root.prepare_connection_editor_modal(window, cx)
            {
                return;
            }
        }
        HostNavigationEvent::DeleteHostRequested { .. }
        | HostNavigationEvent::DeleteLocalProfileRequested { .. }
        | HostNavigationEvent::DeleteGroupRequested { .. } => {
            // The confirmation of deleting remote hosts, local hosts, and groups is all handled
            // directly by the Root in the full workspace mode. This ensures that the currently
            // active central workspace (such as terminals/files tabs) remains intact, without being
            // switched to a blank connection page.
        }
        HostNavigationEvent::ImportSshConfigRequested => {
            // Right-clicking on the blank space will share the same import interface with the
            // bottom bar `+`. If there are any higher-priority modal windows or if it’s not
            // possible to activate the import dialog box, the compact host drawer will remain
            // intact, without losing its original position. Once it can be opened successfully, the
            // drawer can be closed again, and focus can be returned to the previous object.
            if root.connections_modal_is_active()
                || root.connection_prompt_modal_open
                || root.root_confirmation_owner.is_some()
                || root.snippet_editor_modal_open
                || root.custom_agent_manager.is_some()
                || window.has_active_dialog(cx)
            {
                return;
            }
            let Some(panel) = root.connections_panel.clone() else {
                root.status = Some(crate::locale::text(
                    "主机连接服务尚未配置。",
                    "Host connection services are unavailable.",
                ));
                cx.notify();
                return;
            };
            if !panel.read(cx).can_open_ssh_config_import() {
                panel.update(cx, |panel, cx| panel.open_ssh_config_import(window, cx));
                return;
            }
            if root.compact_host_drawer_open {
                root.close_compact_drawer(window, cx);
            }
            panel.update(cx, |panel, cx| panel.open_ssh_config_import(window, cx));
            return;
        }
        HostNavigationEvent::CreateGroupRequested
        | HostNavigationEvent::RenameGroupRequested { .. } => {
            root.set_center_panel(CenterPanel::Connections, window, cx);
        }
        HostNavigationEvent::PinnedContainerSelected { .. }
        | HostNavigationEvent::PinnedContainerOpenRequested { .. }
        | HostNavigationEvent::PinnedContainerRemoveRequested { .. }
        | HostNavigationEvent::PinnedContainerDetailsRequested { .. }
        | HostNavigationEvent::PinnedContainerFilesRequested { .. } => {}
    }

    let Some(panel) = root.connections_panel.clone() else {
        root.status = Some(crate::locale::text(
            "主机连接服务尚未配置。",
            "Host connection services are unavailable.",
        ));
        if let Some(return_panel) = group_editor_return_panel
            && root.center_panel != return_panel
        {
            root.set_center_panel(return_panel, window, cx);
        }
        cx.notify();
        return;
    };

    let mut group_editor_started = false;
    let mut group_editor_failed = false;
    panel.update(cx, |panel, cx| match event {
        HostNavigationEvent::OpenSftpWorkbenchRequested
        | HostNavigationEvent::PluginHostOpenRequested { .. }
        | HostNavigationEvent::HostSelected { .. }
        | HostNavigationEvent::PluginHostSelected { .. }
        | HostNavigationEvent::LocalProfileSelected { .. }
        | HostNavigationEvent::LocalProfileConnectRequested { .. }
        | HostNavigationEvent::PinnedContainerSelected { .. }
        | HostNavigationEvent::PinnedContainerOpenRequested { .. }
        | HostNavigationEvent::PinnedContainerRemoveRequested { .. }
        | HostNavigationEvent::PinnedContainerDetailsRequested { .. }
        | HostNavigationEvent::PinnedContainerFilesRequested { .. } => {}
        HostNavigationEvent::ConnectRequested { host_id } => {
            panel.request_connect_host(host_id, cx)
        }
        HostNavigationEvent::RdpClientOverrideRequested { host_id, mode } => {
            panel.request_connect_rdp_with_mode(host_id, *mode, cx)
        }
        HostNavigationEvent::OpenSftpRequested { host_id } => {
            panel.request_open_sftp_host(host_id, cx)
        }
        HostNavigationEvent::CreateSftpTransferTabRequested { host_id } => {
            panel.request_create_sftp_transfer_tab_host(host_id, cx)
        }
        HostNavigationEvent::EditHostRequested { host_id } => {
            panel.edit_saved_host(host_id, window, cx)
        }
        HostNavigationEvent::PluginHostEditRequested { host_id } => {
            panel.begin_edit_plugin_host(host_id.clone(), window, cx)
        }
        HostNavigationEvent::CopyHostRequested { host_id } => {
            panel.duplicate_saved_host(host_id, window, cx)
        }
        HostNavigationEvent::CopyHostAsSshRequested { host_id } => {
            panel.duplicate_saved_host_as_ssh(host_id, window, cx)
        }
        HostNavigationEvent::DeleteHostRequested { host_id } => {
            panel.request_delete_host(host_id, cx)
        }
        HostNavigationEvent::CreateHostRequested {
            group_id,
            group_explicit,
        } => {
            if *group_explicit {
                panel.begin_create_host_in_group(group_id.as_deref(), window, cx)
            } else {
                panel.begin_create_host(window, cx)
            }
        }
        HostNavigationEvent::CreateLocalProfileRequested { group_id } => {
            panel.begin_create_local_host(group_id.clone(), window, cx)
        }
        HostNavigationEvent::EditLocalProfileRequested { profile_id } => {
            panel.begin_edit_local_host(profile_id.clone(), window, cx)
        }
        HostNavigationEvent::CopyLocalProfileRequested { profile_id } => {
            panel.begin_duplicate_local_host(profile_id.clone(), window, cx)
        }
        HostNavigationEvent::DeleteLocalProfileRequested { profile_id } => {
            panel.request_delete_local_host(profile_id.clone(), window, cx)
        }
        HostNavigationEvent::CreateGroupRequested => {
            group_editor_started = panel.begin_create_group(window, cx);
            group_editor_failed = !group_editor_started;
        }
        HostNavigationEvent::RenameGroupRequested { group_id } => {
            group_editor_started = panel.begin_rename_group(group_id, window, cx);
            group_editor_failed = !group_editor_started;
        }
        HostNavigationEvent::DeleteGroupRequested { group_id } => {
            panel.request_delete_group(group_id, cx)
        }
        HostNavigationEvent::ImportSshConfigRequested => {}
    });
    if let Some(return_panel) = group_editor_return_panel {
        if group_editor_started {
            root.group_rename_return_surface = Some(return_panel);
            if root.compact_host_drawer_open {
                root.close_compact_drawer(window, cx);
                panel.update(cx, |panel, cx| panel.focus_group_name_input(window, cx));
            }
        } else if root.center_panel != return_panel {
            root.set_center_panel(return_panel, window, cx);
        }
    }
    if group_editor_failed {
        root.status = Some(crate::locale::text(
            "分组编辑器未打开。请检查只读恢复状态、未完成的编辑或删除操作后重试。",
            "The group editor could not be opened. Check recovery mode and finish pending edits or deletions before retrying.",
        ));
        cx.notify();
    }
}

/// Compare the latest directory snapshot in the connection panel. Clean up the Root instance that
/// has become invalid, and refresh the target in the operation panel. This is used to share the
/// deletion confirmation and asynchronous directory rereading (such as unknown confirmation or
/// external disk deletion), to avoid leaving any HostId residues.
///
/// @author kongweiguang
pub(super) fn reconcile_selected_host_with_catalog(
    root: &mut RootView,
    panel: &Entity<crate::features::connections::ConnectionsPanel>,
    cx: &mut Context<RootView>,
) -> bool {
    let (clear_remote, clear_plugin) = {
        let panel = panel.read(cx);
        let clear_remote = root
            .selected_host_id
            .as_ref()
            .is_some_and(|id| !panel.contains_remote_host(id));
        let clear_plugin = root
            .selected_plugin_host_id
            .as_ref()
            .is_some_and(|id| !panel.contains_plugin_host(id));
        (clear_remote, clear_plugin)
    };
    if clear_remote {
        root.selected_host_id = None;
    }
    if clear_plugin {
        root.selected_plugin_host_id = None;
    }
    let selection_cleared = clear_remote || clear_plugin;
    if selection_cleared {
        root.refresh_operations_panel_targets(cx);
    }
    selection_cleared
}

/// Keep the connection intent from the local host as a “Profile Target” to avoid reinterpreting its identity during unified list navigation.
///
/// @author kongweiguang
pub(super) fn local_profile_target_request(profile_id: &str) -> TerminalTargetRequest {
    TerminalTargetRequest::ProfileLocal {
        profile_id: profile_id.to_owned(),
    }
}

/// The multiple active panes of the fixed container are not automatically selected. Users need to explicitly determine the target in the workspace.
/// @author kongweiguang
fn select_existing_container_session_target(
    candidates: Vec<(TabId, PaneId)>,
) -> ExistingContainerSessionTarget {
    match candidates.as_slice() {
        [] => ExistingContainerSessionTarget::Missing,
        [(tab_id, pane_id)] => ExistingContainerSessionTarget::Unique {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        },
        _ => ExistingContainerSessionTarget::Multiple,
    }
}

/// When there is only one fully matching active pane in the fixed container, the original tag is reused to avoid switching to other container sessions on the same host.
/// @author kongweiguang
fn activate_container_session_target(
    root: &mut RootView,
    tab_id: &TabId,
    pane_id: &PaneId,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    root.activate_workspace_tab(tab_id, window, cx);
    root.focus_workspace_pane(tab_id.clone(), pane_id.clone(), window, cx);
}

#[derive(Debug, Eq, PartialEq)]
enum ExistingContainerSessionTarget {
    Missing,
    Unique { tab_id: TabId, pane_id: PaneId },
    Multiple,
}

/// The status of hosts is summarized from the real workspace pane, eliminating the need for active focus or network probing to determine connection status.
/// @author kongweiguang
pub(super) fn refresh_host_session_projection(root: &mut RootView, cx: &mut Context<RootView>) {
    let Some(navigation) = root.host_navigation.clone() else {
        return;
    };

    let projection = root
        .workspace_runtime
        .panes()
        .filter_map(|(_, pane)| {
            let (host_id, protocol) = persisted_remote_host(&pane.persisted.target)?;
            if pane
                .persisted
                .remote_host_id
                .as_ref()
                .is_some_and(|persisted_id| persisted_id != &host_id)
            {
                return None;
            }
            if let Some(target) = pane.target.as_ref() {
                if !runtime_target_matches(&host_id, protocol, target) {
                    return None;
                }
            } else if pane.phase == RuntimePanePhase::Ready {
                return None;
            }

            Some(HostSessionProjection {
                host_id,
                status: session_status_for_phase(pane.phase)?,
            })
        })
        .collect();
    navigation.update(cx, |navigation, cx| {
        navigation.set_session_projection(projection, cx)
    });
}

/// Only the explicit remote host identities specified in the persistent targets are used for navigation. The HostId is not determined based on the machine name.
/// @author kongweiguang
fn persisted_remote_host(target: &Option<WorkspaceTargetRef>) -> Option<(HostId, RemoteProtocol)> {
    match target.as_ref()? {
        WorkspaceTargetRef::Ssh { host_id } => Some((host_id.clone(), RemoteProtocol::Ssh)),
        WorkspaceTargetRef::Telnet { host_id } => Some((host_id.clone(), RemoteProtocol::Telnet)),
        WorkspaceTargetRef::Serial { host_id } => Some((host_id.clone(), RemoteProtocol::Serial)),
        WorkspaceTargetRef::Local { .. }
        | WorkspaceTargetRef::DockerContainer { .. }
        | WorkspaceTargetRef::PluginHost { .. }
        | WorkspaceTargetRef::Unavailable { .. } => None,
    }
}

/// If the running target exists, its protocol/host must be consistent with those of the persistent pane. The serial port target does not contain a HostId; only the protocol type needs to be verified.
/// @author kongweiguang
fn runtime_target_matches(
    host_id: &HostId,
    protocol: RemoteProtocol,
    target: &SessionTarget,
) -> bool {
    match (protocol, target) {
        (RemoteProtocol::Ssh, SessionTarget::Ssh(target)) => &target.host_id == host_id,
        // Telnet and Serial protocols do not carry the HostId in their transport targets. The associated identity is determined by the persistent targets within the same pane.
        (RemoteProtocol::Telnet, SessionTarget::Telnet(_)) => true,
        (RemoteProtocol::Serial, SessionTarget::Serial(_)) => true,
        _ => false,
    }
}

/// Map the terminal targets to connection protocols that can be disabled. Local devices and containers do not participate in the activation or deactivation of protocol plugins.
///
/// The connection event carries specific targets, and the protocol cannot be inferred solely based
/// on the HostId. The container logging still uses the original lifecycle gate, to avoid
/// misinterpreting the semantics of SFTP file sessions' start and stop operations in relation to
/// container execution.
///
/// @author kongweiguang
fn connect_target_protocol(target: &SessionTarget) -> Option<RemoteProtocol> {
    match target {
        SessionTarget::Ssh(_) => Some(RemoteProtocol::Ssh),
        SessionTarget::Telnet(_) => Some(RemoteProtocol::Telnet),
        SessionTarget::Serial(_) => Some(RemoteProtocol::Serial),
        SessionTarget::Local(_) | SessionTarget::Container(_) => None,
    }
}

/// During the folding operation phase, the device remains visible. After the closing process is completed, it no longer appears to be connected. Any failures during the closing process will be marked as errors.
/// @author kongweiguang
fn session_status_for_phase(phase: RuntimePanePhase) -> Option<HostSessionStatus> {
    match phase {
        RuntimePanePhase::RestorePending => Some(HostSessionStatus::Opening),
        RuntimePanePhase::Ready => Some(HostSessionStatus::Ready),
        RuntimePanePhase::RestoreFailed | RuntimePanePhase::CloseFailed => {
            Some(HostSessionStatus::Failed)
        }
        RuntimePanePhase::Closing => None,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_connections.rs"]
mod tests;

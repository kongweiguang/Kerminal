//! Root 侧主机导航与已保存连接事件的轻量协调。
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
    /// 窗口状态桥只获取现有导航实体，避免重新创建实体导致展开状态丢失。
    /// @author kongweiguang
    pub(crate) fn host_navigation_entity(
        &self,
    ) -> Option<Entity<crate::features::connections::HostNavigation>> {
        self.host_navigation.clone()
    }
}

/// SFTP 预检可跨越外部连接确认模态，但不能跨越用户后来的中央页面或标签导航。
pub(super) struct SftpNavigationRequest {
    pub(super) request_id: String,
    pub(super) navigation_generation: u64,
}

impl SftpNavigationRequest {
    /// 同时比较操作身份与中央导航代次；主机相同也不能接收上一轮请求的迟到结果。
    ///
    /// @author kongweiguang
    pub(super) fn accepts(&self, request_id: &str, navigation_generation: u64) -> bool {
        self.request_id == request_id && self.navigation_generation == navigation_generation
    }
}

/// 预检结果的消费状态；被新请求替代的回执必须静默丢弃，避免覆盖更新状态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SftpNavigationReceiptDisposition {
    Accepted,
    NavigationChanged,
    Superseded,
    Missing,
}

/// 单一连接面板的新建主机回执只可回投发起时的文件面板和侧别。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingSftpHostCreation {
    pub(super) request_id: String,
    pub(super) workbench_tab_id: TabId,
    pub(super) navigation_generation: u64,
    pub(super) saved_host: Option<(HostId, bool)>,
    pub(super) origin: Option<FileSftpOrigin>,
}

/// 仅保存面板稳定身份和选择代次，不用全局活动主机代替实际发起者。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct FileSftpOrigin {
    pub(super) source: FilesWorkspaceSelection,
    pub(super) pane_id: u64,
    pub(super) side: FilePaneSide,
    pub(super) generation: u64,
    pub(super) navigation_generation: u64,
}

/// 文件选择提示同一时间只有一个 owner，但左右各自的请求可以独立排队。
#[derive(Clone, Debug)]
pub(super) struct FileSftpSelectionRequest {
    pub(super) request_id: String,
    pub(super) host_id: HostId,
    pub(super) origin: FileSftpOrigin,
}

/// 请求身份优先于导航校验；先到的旧回执不能消费新预检或覆盖其可见状态。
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

/// 持久传输标签请求成功后，切页只影响是否激活，不应丢弃用户明确创建的结果。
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

/// 新建主机只在原标签身份和导航代次均有效时启动自动预检。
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
    /// 按原工作区身份找回面板，不能让已关闭标签或新建面板继承旧选择请求。
    ///
    /// @author kongweiguang
    fn file_sftp_origin_pane(&self, origin: &FileSftpOrigin) -> Option<Entity<FilesPane>> {
        let pane = match &origin.source {
            FilesWorkspaceSelection::Workbench => self.files_pane.clone(),
            FilesWorkspaceSelection::TransferTab(tab_id) => self.workspace_files.files_pane(tab_id),
        }?;
        (pane.entity_id().as_u64() == origin.pane_id).then_some(pane)
    }

    /// 回执必须同时属于当前可见工作区、原侧和原选择代次，单独打开的标签也不能互相回投。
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

    /// 只接受当前中央视图发起的选择，不从活动终端或左栏所选主机推断来源。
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

    /// 保留两侧独立意图；同侧新代次只替换对应排队或正在预检的旧目标。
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

    /// 连接面板当前只保留外部用户名/密码等确认层；顺序执行预检而不取消另一侧的待处理请求。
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

    /// 已消失的面板和过期代次在出队时跳过，避免把连接确认对话框投到后来打开的页面。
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

    /// 页面离开时立即解除每侧等待；连接准备若已开始仍由连接面板等待回执后释放队列。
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

    /// 切换或关闭一个主机标签只撤销该侧原代次，不打断另一侧排队的连接意图。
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

    /// 只清理已确认关闭的传输标签所属请求，后台标签关闭不打断其他面板与侧别。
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

    /// 快速打开与上下文主机链接只更新左栏选择和运维目标，保留当前中央工作区。
    /// 目标失效时不打开空连接页；展开侧栏让真实选择或错误反馈可见。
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

    /// 新建表单冻结当前文件面板与侧别；保存和模态关闭后仍需校验原工作区身份。
    /// SFTP 被禁用时在捕获来源与打开模态前拒绝，保留面板和原选择，不写入 pending。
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

        // 表单只替代该侧未提交的选择；另侧请求可保留，待模态关闭后继续。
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

    /// 端点所属 SSH 主机的 SSH 单元禁用时，SFTP 打开/传输仍依赖该连接能力，必须一并拒绝。
    /// 导航快照缺失时保持原有 SFTP 单检查：事件身份可能来自上一代目录，不能把尚未同步
    /// 的刷新误判成协议变化；与 MCP files_tools 的“SSH 端点额外要求 ssh”保持一致。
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

    /// 保存回执和模态观察器共享同一恢复入口；模态关闭前保留资格，关闭后最多消费一次。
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

/// Root 统一处理连接动作、配置导航和文件选择；选择器回执仍受编辑器代次约束。
///
/// 返回值供 Root 事件桥维持既有分发契约；迟到共享打开会被拒绝，独立传输成功可在后台落 Tab。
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
            // 导航和面板都可能在目录刷新前捕获旧目标；创建会话前按冻结启用视图再拒绝一次。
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
            // 历史字段名继续携带本地主机 ID；模板只供无显式 ID 的默认终端使用。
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
            // 独立传输标签同样需要 SFTP 能力；SSH 端点还依赖 SSH 单元。禁用时保留原导航材料，
            // 不创建后台资源。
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
            // 面板预检与导航快照可能来自不同刷新时点；真正提交文件目标前再核对一次
            // 冻结启用视图，防止等待中的回执在 SFTP/SSH 被禁用后继续读取远端目录。
            let sftp_disabled = root
                .services
                .hosts
                .as_ref()
                .is_some_and(|hosts| !hosts.protocol_enabled(RemoteProtocol::Sftp));
            // 导航快照缺失时 `sftp_endpoint_ssh_disabled` 返回 false：事件身份可能来自
            // 上一代未刷新的目录，不能把尚未同步的更新误判成协议变化，因此保留 SFTP
            // 单检查语义。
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
            // 面板列表和导航可能来自不同刷新时点；文件工作区打开前再按启用视图拒绝禁用
            // SFTP，SSH 端点还须同时确认 SSH 单元仍启用。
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
                    // 预检未创建文件浏览资源，迟到结果可安全拒绝，无需重绑或取消其它工作台任务。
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

/// 按用途限制原生选择器类型，包括 RDP 共享目录，避免将可执行文件误选为目录。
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

/// 按外部请求的明确意图分流；SFTP 和 SSH terminal 分别交给各自 lease owner 接管。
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

/// 把经过密码认证与连接准备就绪的 SFTP 目标交给文件面板，并让面板先独立 retain lease。
///
/// 连接事件携带的 lease 只在本次交接期间借用；面板返回成功前不会假设它已经接管运行时目标，成功后显式激活共享工作台 Tab。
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

/// 展示已脱敏的外部路由失败原因；失败前没有消费者接管 lease，可由事件生命周期正常释放。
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

/// 保留外部 SSH 命令的 argv 边界，避免把不可信参数拼成远端 shell 字符串。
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

/// 预留 transient workspace pane 并把独立 lease 交给 Root session owner。
///
/// 外部命令只进运行态 `SshSessionTarget`；持久 pane 仅存外部 HostId 且由 save projection 剔除，
/// 因而命令 argv 与临时凭据不会进入 workspace v3 文件。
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

/// 首次 Ready ACK 后先消费外部请求的一次性 SFTP 意图，再尝试独立打开文件工作区。
///
/// 一旦开始 follow-up 就不因缺服务、失效 lease 或 SFTP 错误在重连时自动重放；
/// 外部文件面板保留自己的 lease，失败只显示可见错误，不影响已就绪 SSH pane。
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
/// 在连接面板展示外部终端的用户可识别名称；无别名时使用规范化 endpoint 主机名。
fn external_terminal_title(target: &ExternalRoutedTarget) -> String {
    target
        .display_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| target.identity.endpoint.host.clone())
}

/// 建立不含凭据、argv 或工作目录的持久化 pane 意图；这些内容只留在运行态目标中。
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

/// 只有创建会话尚未交给 session owner 时才取消代次并移除空运行态占位。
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

/// 新建标签保存精确远端身份和左右起始目录；本地路径不可序列化时不写入不完整快照。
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
/// 仅当连接页仍是当前中心页时恢复重名前的工作区，保留显式导航优先级。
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

/// 消费保存/取消的分组编辑完成结果；迟到回执不会覆盖随后切换的工作区。
/// 返回属于临时导航恢复，保留原文件展示来源，不将独立传输页当成重新打开共享工作台。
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

/// Root 只允许固定当前 SSH pane 或文件 Tab 宿主下、且摘要与事件目标完全一致的容器。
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

/// 重复固定更新同一个稳定身份，并把选中状态一并写入快照。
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

/// 选择只更新 selectedMachineId，不触碰活动标签、焦点 pane 或任何终端资源。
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

/// 移除选中的容器时清空侧栏选择，pin 差集由 codec 生成兼容移除标记。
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

/// 导航选择和容器 pin 复用同一 workspace snapshot CAS 保存路径。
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

/// 只复用目标完全相同的 Ready/Opening 容器会话，多个候选时要求用户自行选择。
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

/// 只有同 HostId、运行时和完整容器 ID 的运行态容器会话可被重复打开时复用。
/// @author kongweiguang
fn runtime_container_target_matches(requested: &ContainerTarget, target: &SessionTarget) -> bool {
    matches!(target, SessionTarget::Container(target)
        if target.host_id == requested.host_id
            && target.runtime == requested.runtime
            && target.container_id == requested.container_id)
}

/// 选择或移除固定容器时只改 sidebar projection，并经同一 CAS 保存入口闭环。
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

/// Pin 在 workspace 中消失时同步清空选中态；codec 会据此记录旧主机侧栏移除标记。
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

/// 双击复用唯一同目标容器会话，否则创建默认容器 shell；所有入口都绑定原 SSH HostId。
/// 已有会话直接复用，不因插件新近禁用而截断正在运行的目标；新建/重开则必须在派生
/// 终端前同时确认 SSH 与 containers 单元仍启用。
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
    // 已有容器会话直接复用，不因插件新近禁用而截断正在运行的目标；只有新建/重开
    // 必须在创建终端前同时核对 SSH 与 containers 单元，避免继续派生远端资源。
    if matches!(&existing, ExistingContainerSessionTarget::Missing) {
        let ssh_disabled = root
            .services
            .hosts
            .as_ref()
            .is_some_and(|hosts| !hosts.protocol_enabled(RemoteProtocol::Ssh));
        // 空工具目录表示测试或离线装配未注入插件声明，按启用处理；与冻结视图和工作区
        // 恢复保持一致，避免禁用判定只覆盖已声明内置工具而误伤轻量装配。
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

/// 路由主机与本地 Profile 意图；容器目标由活动终端绑定，不从左栏选择或覆盖。
///
/// 主机单击只更新导航选择，不打开中央详情；配置操作由明确的编辑、复制或删除动作进入。
/// 创建/重命名共享原工作区返回点，中心不再打开重复连接目录。
/// 本地主机表单复用 ConnectionsPanel 的编辑器模态；连接与传输继续使用原有会话路径。
/// 每次显式终端连接意图都会交给连接面板预检并创建独立会话，不因同主机已有 pane 而改为激活旧标签。
/// 顶部工作台和折叠直接路由现有 Root 状态，不要求选中主机或先创建终端。
/// 新建事件保留可空分组，背景/未分组与已保存分组复用同一编辑器门禁。
/// 扩展主机通过冻结提供方打开，不转入只理解内置协议的编辑面板。
/// @author kongweiguang
pub(super) fn handle_host_navigation_event(
    root: &mut RootView,
    event: &HostNavigationEvent,
    window: &mut Window,
    cx: &mut Context<RootView>,
) {
    // 后来的侧栏操作优先；连接准备或终端就绪的迟到结果不能重开容器工具。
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
        // 忽略编辑中重复触发，避免重置分组草稿或覆盖原工作区返回点。
        return;
    }
    match event {
        HostNavigationEvent::OpenSftpWorkbenchRequested => {
            // 导航按钮在同一刷新帧会隐藏，但快捷键、旧帧点击或迟到事件仍可能到达；
            // 在打开文件资源前复查冻结启用视图，禁用时只写状态，不切换中央工作区。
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
            // 目录选择不启动隐藏详情读取，也不改变终端布局或 Agent 的冻结目标。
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
            // 扩展选择不能沿用上一个 SSH 主机作为运维目标，也不重绑正在运行的任务。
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
            // 编辑草稿只覆盖 Root 当前工作区；缺服务时继续落到下方可见错误分支。
            if root.connections_panel.is_some() && !root.prepare_connection_editor_modal(window, cx)
            {
                return;
            }
        }
        HostNavigationEvent::DeleteHostRequested { .. }
        | HostNavigationEvent::DeleteLocalProfileRequested { .. }
        | HostNavigationEvent::DeleteGroupRequested { .. } => {
            // 远端主机、本地主机与分组删除确认均由 Root 全工作区模态层直接承载，
            // 保持当前活动中央工作区（如终端/文件标签）不被切到空白连接页。
        }
        HostNavigationEvent::ImportSshConfigRequested => {
            // 空白处右键与底栏 `+` 共用同一导入入口；存在任一更高优先级模态或无法拉起导入框时
            // 保留紧凑主机抽屉不丢失原位置，确认可打开后再收起抽屉并归还前置焦点。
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

/// 对照连接面板最新目录快照清理 Root 已失效的主机选中态并刷新运维面板目标；
/// 供删除完成回执与异步目录重读（如未知回执或外部磁盘删除）共用，避免悬空 HostId 残留。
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

/// 将本地主机连接意图保留为 Profile 目标，防止统一列表导航时重解释其身份。
///
/// @author kongweiguang
pub(super) fn local_profile_target_request(profile_id: &str) -> TerminalTargetRequest {
    TerminalTargetRequest::ProfileLocal {
        profile_id: profile_id.to_owned(),
    }
}

/// 固定容器的多个活动 pane 不自动猜选，需由用户在工作区明确确定目标。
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

/// 固定容器只有一个完全匹配的活动 pane 时复用原标签，避免切换到同主机的其他容器会话。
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

/// 从真实 workspace pane 汇总主机行状态，不用活动焦点或网络探测推断连接状态。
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

/// 仅把持久目标中显式的远程主机身份用于导航，不从 machine 名称猜 HostId。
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

/// 运行目标若存在必须与持久 pane 的协议/主机一致；串口 target 不含 HostId，只核对协议类型。
/// @author kongweiguang
fn runtime_target_matches(
    host_id: &HostId,
    protocol: RemoteProtocol,
    target: &SessionTarget,
) -> bool {
    match (protocol, target) {
        (RemoteProtocol::Ssh, SessionTarget::Ssh(target)) => &target.host_id == host_id,
        // Telnet 和 Serial 的 transport target 不携带 HostId；关联身份由同 pane 的持久目标确定。
        (RemoteProtocol::Telnet, SessionTarget::Telnet(_)) => true,
        (RemoteProtocol::Serial, SessionTarget::Serial(_)) => true,
        _ => false,
    }
}

/// 把终端目标映射到可禁用的连接协议；本地与容器不参与协议插件启停。
///
/// 连接事件同时携带具体目标，不能仅凭 HostId 推断协议；容器记录仍沿用原来的
/// 生命周期门禁，避免把 SFTP 文件会话的启停语义误套到容器执行。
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

/// 折叠运行阶段为可见状态；Closing 不再显示为已连接，失败关闭保留错误标记。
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

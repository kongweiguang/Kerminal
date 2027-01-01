//! 本机与远端文件工作区；页面只编排文件、书签与传输用例。
//!
//! @author kongweiguang

mod context_menu;
mod dialog;
mod directory_follow;
mod drag_drop;
mod host_key;
mod host_picker;
mod host_tabs;
mod permissions;
mod remote_clipboard;
mod render;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../../../tests/acceptance/features/files/right_rail_acceptance.rs"]
mod right_rail_acceptance;
mod selection;
mod target_names;
mod transfer_queue;
mod transfer_refresh;
#[cfg(feature = "right-rail-acceptance")]
#[path = "../../../tests/acceptance/features/files/transfer_workspace_acceptance.rs"]
mod transfer_workspace_acceptance;
mod tree;
mod view_mode;
mod workspace_context;

pub use host_picker::{CreateSftpHostRequested, FilePaneSide, SftpHostRequested};
#[cfg(feature = "right-rail-acceptance")]
pub use right_rail_acceptance::transfers::{
    RightRailSftpTransferItem, RightRailSftpTransferTarget,
};
pub(crate) use target_names::{FileTargetNameLookup, FileTargetNameState, SftpHostChoice};

use std::{path::PathBuf, time::Instant};

use gpui_kit::{Context, Entity, EventEmitter, Subscription, Window, component::input::InputState};
use kerminal_application::{
    ApplicationTaskExecutor,
    files::FileService,
    platform::external_launch::ExternalTargetLease,
    preferences::InterfaceDensity,
    sessions::UiSessionBinding,
    transfers::{TransferOrigin, TransferQueryScope, TransferRecoveryRecord, TransferService},
};
use kerminal_domain::files::{
    BookmarkTarget, FileBookmark, FileEndpoint, FileEntry, TransferSummary,
};
use kerminal_domain::identity::HostId;
pub(crate) use view_mode::FilesViewMode;
use workspace_context::CompactFilesContext;
pub(crate) use workspace_context::FileBrowserContextSnapshot;
pub use workspace_context::{FileWorkspaceDirectoryChanged, OpenDirectoryInWorkspaceRequested};

use crate::features::connections::host_key_dialog::HostKeyIssue;
use crate::locale;
use crate::ui_motion::{TargetDataEntrance, motion_allowed};
use host_key::DirectoryReadAttempt;
#[cfg(test)]
use transfer_refresh::TransferRefreshScope;

/// 文件面板冻结编辑目标及其独立临时连接 owner，避免切换终端后文档失去原目标。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenFileRequested {
    pub endpoint: FileEndpoint,
    pub external_target_lease: Option<ExternalTargetLease>,
}

/// 工作区中的文件行请求 Root 激活仍然存在的 editor endpoint。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActivateEditorFileRequested {
    pub(crate) endpoint: FileEndpoint,
}

/// 文件面板只向 Root 投递端点变化与主机选择，不在 UI 安装远端 Shell 配置。
#[derive(Clone, Debug)]
pub(crate) enum FilesPaneEvent {
    HostKeyChallenge {
        side: FilePaneSide,
        generation: u64,
        endpoint: FileEndpoint,
        issue: HostKeyIssue,
    },
    TransferEndpointsChanged {
        left: FileEndpoint,
        right: Option<FileEndpoint>,
    },
    CancelHostSelection {
        side: FilePaneSide,
        generation: u64,
    },
    ViewModeChanged(FilesViewMode),
}

mod actions;
mod browser_state;
mod directory_ops;
mod endpoints;
mod navigation;
mod transfers_ops;
mod tree_ops;

use browser_state::*;
pub(crate) use endpoints::parent_endpoint;
use endpoints::*;
use transfers_ops::*;

/// 本机与远端文件工作区的共享状态实体；只编排文件、书签与传输用例。
///
/// @author kongweiguang
pub struct FilesPane {
    files: FileService,
    transfers: TransferService,
    executor: ApplicationTaskExecutor,
    target_name_lookup: FileTargetNameLookup,
    target_names: FileTargetNameState,
    panels: [BrowserPanel; 2],
    directory_navigation_generations: [u64; 2],
    local_directories: [PathBuf; 2],
    locked_left_host_id: Option<HostId>,
    external_target_lease: Option<ExternalTargetLease>,
    active_side: usize,
    follow_terminal_directory: bool,
    current_terminal_endpoint: Option<FileEndpoint>,
    current_terminal_binding: Option<UiSessionBinding>,
    compact_context: CompactFilesContext,
    /// 只标记通过纯浏览快照交接的清单；下一次精确文件目标绑定后即消费。
    restored_file_browser_endpoint: Option<FileEndpoint>,
    /// 中央目录页只复用右侧 BrowserPanel，不携带传输台的双端编排外壳。
    file_workspace_layout: bool,
    /// 只标记自动跟随发起的根读取；关闭开关不能取消用户手动导航。
    terminal_directory_follow_generation: Option<u64>,
    bookmarks: Vec<FileBookmark>,
    bookmarks_target: Option<BookmarkTarget>,
    bookmark_request_target: Option<BookmarkTarget>,
    bookmark_gate: crate::primitives::RequestGate,
    bookmark_error: Option<String>,
    bookmark_error_target: Option<BookmarkTarget>,
    transfer_origin: Option<TransferOrigin>,
    transfer_query_scope: TransferQueryScope,
    /// 来源/筛选往返也撤销旧动作反馈；普通队列回读不能推进此代次。
    transfer_query_generation: u64,
    current_source_scope: TransferQueryScope,
    all_transfer_rows: Vec<TransferSummary>,
    transfer_rows: Vec<TransferSummary>,
    /// 仅在同工作台由「全部」切往「当前来源」且回读尚未返回时置位，避免旧全局终态行误闪清理按钮。
    transfer_rows_stale_for_scope: bool,
    transfer_recovery_rows: Vec<TransferRecoveryRecord>,
    queue: transfer_queue::TransferQueueUi,
    host_picker: host_picker::HostPickerState,
    transfer_submission_busy: bool,
    transfer_submission_generation: u64,
    transfer_submission: Option<TransferSubmission>,
    #[cfg(target_os = "windows")]
    drag_out_generation: u64,
    pending_transfer_conflict: Option<PendingTransferConflict>,
    permissions: permissions::PermissionEditor,
    compact_layout: bool,
    /// 右栏 SFTP 是否真实可见；隐藏时立即落位并停止帧请求，但不取消已发起的目录读取。
    active: bool,
    /// 只有紧凑右栏在新文件系统/宿主的首个成功目录结果上播放一次数据入场。
    data_entrance: TargetDataEntrance,
    /// 入场武装等待的目标读取端点；只有该端点自身的成功回执可以消费入场，
    /// 手动下钻、普通刷新等其它读取不得借用或代为消费播放资格。
    data_entrance_request: Option<FileEndpoint>,
    /// 记录 `ready` 真正启动入场的次数，供运行态遥测与回归核验直接读取。
    started_entrances: usize,
    /// 可选的系统侧动效覆盖；应用内 reduce_motion 仍由生产门禁优先判定，默认 `None`。
    motion_override: Option<bool>,
    view_mode: view_mode::FilesViewMode,
    show_hidden_files: bool,
    status: Option<String>,
    status_details_expanded: bool,
    file_row_height: f32,
    initialized: bool,
    queue_watch_started: bool,
    delete_confirmation: Option<Vec<FileEntry>>,
    delete_action_busy: bool,
    name_input: Option<Entity<InputState>>,
    _name_subscription: Option<Subscription>,
    name_action: Option<NameAction>,
    name_action_side: Option<usize>,
    name_action_target: Option<FileEndpoint>,
    name_action_busy: bool,
    permission_dialog_target: Option<(usize, FileEndpoint)>,
    global_dialog_close_focus: Option<gpui_kit::FocusHandle>,
}

/// 共用短名称输入仅表达当前待执行的单项文件动作，不缓存或拼接不可信路径。
#[derive(Clone, Copy, PartialEq, Eq)]
enum NameAction {
    CreateDirectory,
    Rename,
}

/// 上传选择器按菜单命令限制系统选择范围。
#[derive(Clone, Copy)]
enum UploadSelectionKind {
    Files,
    Directories,
}

impl FilesPane {
    /// 目录只读缓存可重建，但文件写入、待确认冲突和未提交名称必须留在原窗口。
    ///
    /// @author kongweiguang
    pub(crate) fn window_transfer_blocked(&self) -> bool {
        self.transfer_submission_busy
            || self.transfer_submission.is_some()
            || self.pending_transfer_conflict.is_some()
            || self.delete_confirmation.is_some()
            || self.delete_action_busy
            || self.name_action.is_some()
            || self.name_action_busy
            || self.permission_dialog_target.is_some()
            || self.permissions.busy
            || self.queue.has_pending_recovery_dismissal()
            || self.queue.has_pending_retry()
            || self.queue.has_pending_discard()
            || self
                .host_picker
                .target_pending
                .iter()
                .any(|pending| *pending)
    }

    /// 组合根传入的 Local endpoint 是浏览起点，左右本机栏都从该目录开始而不依赖进程启动目录。
    /// 写操作的导航身份独立于读取代次，普通刷新不能使在途结果失去反馈。
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        files: FileService,
        transfers: TransferService,
        executor: ApplicationTaskExecutor,
        target_name_lookup: FileTargetNameLookup,
        endpoint: FileEndpoint,
    ) -> Self {
        let local_directory = match &endpoint {
            FileEndpoint::Local { path } => path.clone(),
            _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };
        let local = FileEndpoint::Local {
            path: local_directory.clone(),
        };
        let target = endpoint;
        Self {
            files,
            transfers,
            executor,
            target_name_lookup,
            target_names: FileTargetNameState::default(),
            panels: [BrowserPanel::new(local), BrowserPanel::new(target)],
            directory_navigation_generations: [0, 0],
            local_directories: [local_directory.clone(), local_directory],
            locked_left_host_id: None,
            external_target_lease: None,
            active_side: 1,
            follow_terminal_directory: false,
            current_terminal_endpoint: None,
            current_terminal_binding: None,
            compact_context: CompactFilesContext::Unavailable,
            restored_file_browser_endpoint: None,
            file_workspace_layout: false,
            terminal_directory_follow_generation: None,
            bookmarks: Vec::new(),
            bookmarks_target: None,
            bookmark_request_target: None,
            bookmark_gate: crate::primitives::RequestGate::new(),
            bookmark_error: None,
            bookmark_error_target: None,
            transfer_origin: Some(TransferOrigin::SharedWorkbench),
            transfer_query_scope: TransferQueryScope::All,
            transfer_query_generation: 0,
            current_source_scope: TransferQueryScope::origins([TransferOrigin::SharedWorkbench]),
            all_transfer_rows: Vec::new(),
            transfer_rows: Vec::new(),
            transfer_rows_stale_for_scope: false,
            transfer_recovery_rows: Vec::new(),
            queue: transfer_queue::TransferQueueUi::default(),
            host_picker: host_picker::HostPickerState::default(),
            transfer_submission_busy: false,
            transfer_submission_generation: 0,
            transfer_submission: None,
            #[cfg(target_os = "windows")]
            drag_out_generation: 0,
            pending_transfer_conflict: None,
            permissions: permissions::PermissionEditor::default(),
            compact_layout: false,
            active: false,
            data_entrance: TargetDataEntrance::default(),
            data_entrance_request: None,
            started_entrances: 0,
            motion_override: None,
            view_mode: view_mode::FilesViewMode::List,
            show_hidden_files: true,
            status: None,
            status_details_expanded: false,
            file_row_height: file_list_row_height(InterfaceDensity::Compact),
            initialized: false,
            queue_watch_started: false,
            delete_confirmation: None,
            delete_action_busy: false,
            name_input: None,
            _name_subscription: None,
            name_action: None,
            name_action_side: None,
            name_action_target: None,
            name_action_busy: false,
            permission_dialog_target: None,
            global_dialog_close_focus: None,
        }
    }

    /// 按宿主实际槽位切换紧凑展示，避免用整窗宽度误判右侧 dock 的可用空间。
    ///
    /// @author kongweiguang
    pub fn set_compact_layout(&mut self, compact: bool, cx: &mut Context<Self>) {
        if self.compact_layout == compact {
            return;
        }
        self.compact_layout = compact;
        if compact {
            self.set_transfer_origin(None, cx);
        } else {
            self.permission_dialog_target = None;
            // 中央工作区不使用局部入场；换挂时撤销等待和残留动画，避免回到右栏后补播。
            self.disarm_target_data_entrance(cx);
        }
        if !compact && self.initialized && self.panels[0].listing.is_none() {
            self.load_panel(0, cx);
        }
        cx.notify();
    }

    /// 右栏真实可见性只驱动动效生命周期，不启动、取消或改写任何目录读取。
    /// 隐藏时立即落位，但保留尚未消费的目标等待，使首个成功结果能按原身份静默消费。
    ///
    /// @author kongweiguang
    pub(crate) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if !active {
            self.data_entrance.settle();
        }
        cx.notify();
    }

    /// 切换来源立即撤销旧投影和未受理操作，已入队批次继续使用提交时冻结的身份。
    ///
    /// @author kongweiguang
    pub(crate) fn set_transfer_origin(
        &mut self,
        origin: Option<TransferOrigin>,
        cx: &mut Context<Self>,
    ) {
        if self.transfer_origin == origin {
            return;
        }
        self.cancel_transfer_preparation(cx);
        self.transfer_query_generation = self.transfer_query_generation.wrapping_add(1);
        self.transfer_origin = origin.clone();
        self.current_source_scope = TransferQueryScope::origins(origin);
        self.set_transfer_query_scope(self.current_source_scope.clone(), cx);
    }

    /// 关闭门禁只读取当前面板来源，避免把另一 pane/tab 的入队状态当成目标来源状态。
    ///
    /// @author kongweiguang
    pub(crate) fn transfer_origin_matches(&self, origin: &TransferOrigin) -> bool {
        self.transfer_origin.as_ref() == Some(origin)
    }

    /// 复用全局界面密度偏好驱动文件行高，确保分页键步幅与真实可见行数一致。
    ///
    /// @author kongweiguang
    pub(crate) fn set_interface_density(
        &mut self,
        density: InterfaceDensity,
        cx: &mut Context<Self>,
    ) {
        let row_height = file_list_row_height(density);
        if self.file_row_height == row_height {
            return;
        }
        self.file_row_height = row_height;
        cx.notify();
    }

    /// 表头切换排序列只重绘列表，不重新读取目录或触碰传输任务。
    ///
    /// @author kongweiguang
    fn toggle_sort(&mut self, side: usize, column: FileSortColumn, cx: &mut Context<Self>) {
        self.panels[side].sort.toggle(column);
        cx.notify();
    }

    /// 文件类型筛选切换时同步裁剪不可见选择与键盘焦点，防止筛选隐藏项仍进入删除或传输批次。
    ///
    /// @author kongweiguang
    fn set_file_entry_filter(
        &mut self,
        side: usize,
        filter: view_mode::FileEntryFilter,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.panels.get_mut(side) else {
            return;
        };
        if panel.entry_filter == filter {
            return;
        }
        panel.entry_filter = filter;
        let visible_names = self.visible_names(side);
        let directory = self.panels[side].endpoint.clone();
        self.panels[side].selection.retain_visible(&visible_names);
        self.panels[side]
            .keyboard_focus
            .retain_visible(&directory, &visible_names);
        if self.panels[side]
            .selected
            .as_ref()
            .is_some_and(|selected| !visible_names.iter().any(|name| name == &selected.name))
        {
            self.panels[side].selected = self.selected_entries(side).into_iter().next();
        }
        self.delete_confirmation = None;
        cx.notify();
    }

    /// 终端会话与可信目录原子同步；文件工作区使用独立入口，不再从缺少 binding 推断文件跟随。
    /// 同主机换终端仍保留清单，SSH 目录跟随继续受原偏好约束。
    /// 目标失效仍撤销旧数据；跟随以在途目录为准，避免 A→B→A 的慢响应覆盖最新位置。
    ///
    /// @author kongweiguang
    ///
    pub(crate) fn set_current_terminal_target(
        &mut self,
        endpoint: Option<FileEndpoint>,
        lease: Option<ExternalTargetLease>,
        binding: Option<UiSessionBinding>,
        cx: &mut Context<Self>,
    ) {
        let endpoint = endpoint.filter(|_| binding.is_some());
        let binding_changed = self.current_terminal_binding != binding;
        let mut action = compact_target_update_action(
            self.current_terminal_endpoint.as_ref(),
            self.panels[1]
                .requested_endpoint
                .as_ref()
                .unwrap_or(&self.panels[1].endpoint),
            endpoint.as_ref(),
            self.follow_terminal_directory,
        );
        if binding_changed
            && self.follow_terminal_directory
            && matches!(endpoint, Some(FileEndpoint::Remote { .. }))
            && action == CompactTargetUpdateAction::Unchanged
        {
            action = CompactTargetUpdateAction::FollowDirectory;
        }
        if action == CompactTargetUpdateAction::Unavailable {
            self.compact_context = CompactFilesContext::Unavailable;
            if self.compact_target_is_cleared() {
                return;
            }
            self.disarm_target_data_entrance(cx);
            self.current_terminal_endpoint = None;
            self.current_terminal_binding = None;
            self.external_target_lease = None;
            self.invalidate_compact_target(cx);
            cx.notify();
            return;
        }
        let Some(endpoint) = endpoint else {
            unreachable!("only a validated local or SSH endpoint can update the compact file rail")
        };
        let retained_lease = match &endpoint {
            FileEndpoint::Remote { host_id, .. } => {
                let current_lease = self
                    .external_target_lease
                    .as_ref()
                    .filter(|current| current.host_id() == host_id);
                match lease.as_ref() {
                    Some(lease) if lease.host_id() == host_id => match current_lease {
                        Some(current) => Some(current.clone()),
                        None => match lease.retain() {
                            Ok(lease) => Some(lease),
                            Err(error) => {
                                let message = localized_error(&error);
                                if !self.compact_target_error_is_current(&message) {
                                    self.current_terminal_endpoint = None;
                                    self.external_target_lease = None;
                                    self.disarm_target_data_entrance(cx);
                                    self.invalidate_compact_target(cx);
                                    self.status = Some(message);
                                    cx.notify();
                                }
                                return;
                            }
                        },
                    },
                    Some(_) => {
                        self.reject_compact_target_lease(cx);
                        return;
                    }
                    None => current_lease.cloned(),
                }
            }
            FileEndpoint::Local { .. } if lease.is_none() => None,
            FileEndpoint::Local { .. } | FileEndpoint::Container { .. } => {
                self.reject_compact_target_lease(cx);
                return;
            }
        };

        let target_changed = self.current_terminal_endpoint.as_ref() != Some(&endpoint);
        let lease_changed = self.external_target_lease != retained_lease;
        if action == CompactTargetUpdateAction::Unchanged
            && !target_changed
            && !lease_changed
            && !binding_changed
        {
            return;
        }

        self.compact_context = binding
            .clone()
            .map(CompactFilesContext::Terminal)
            .unwrap_or(CompactFilesContext::Unavailable);
        self.current_terminal_binding = binding;
        self.current_terminal_endpoint = Some(endpoint.clone());
        self.external_target_lease = retained_lease;

        // 文件系统切换清除旧目标；终端来源遵守本机保留和 SSH opt-in。
        let should_notify = match action {
            CompactTargetUpdateAction::BindTarget => {
                // 只有真实文件系统/宿主切换才武装一次入场；普通刷新、同主机目录跟随和树读取不触发。
                self.begin_target_data_entrance(endpoint.clone(), cx);
                self.invalidate_compact_target(cx);
                self.panels[1].endpoint = endpoint.clone();
                self.panels[1].navigation_history.reset(endpoint.clone());
                self.open_endpoint_on_side(1, endpoint, cx);
                true
            }
            CompactTargetUpdateAction::FollowDirectory => {
                // 同一 SSH 宿主内切换分屏也可能真正换目录；只有 binding 与终端目录同时变化才登记入场，
                // 同 pane 的 cwd 跟随则先撤销可能残留的等待，避免本次普通读取借用旧代次播放。
                // 右栏已显示同一目录（或同路径读取在途）时跳过重读：数据没有变化，
                // 重新读取并把可见数据压暗再淡入只是无意义的重复请求。
                let arm_entrance = binding_changed && target_changed;
                let committed_same_directory = self.panels[1]
                    .listing
                    .as_ref()
                    .is_some_and(|listing| listing.directory == endpoint)
                    && self.panels[1]
                        .requested_endpoint
                        .as_ref()
                        .is_none_or(|pending| pending == &endpoint);
                if !binding_changed || committed_same_directory {
                    self.disarm_target_data_entrance(cx);
                }
                if !committed_same_directory {
                    self.follow_terminal_directory_to(endpoint, arm_entrance, cx);
                }
                // 跳过重读时不登记跟随取消资格：取消资格只属于 follow_terminal_directory_to
                // 发起的读取。此处在途请求可能是用户手动刷新（load_panel_at 已清空登记），
                // 凭空写回会让关闭跟随误取消用户请求，违反“关闭只取消自动跟随”。
                true
            }
            CompactTargetUpdateAction::PreservePath => lease_changed || binding_changed,
            CompactTargetUpdateAction::Unchanged => lease_changed || binding_changed,
            CompactTargetUpdateAction::Unavailable => false,
        };
        if should_notify {
            cx.notify();
        }
    }

    /// 验收只接受已绑定主机下精确目录的已提交 listing；导航仍由普通面板加载链执行。
    /// 只把该目录读取错误作为失败，传输取消等独立操作提示不能污染下一次目录就绪判断。
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_ready(
        &self,
        host_id: &HostId,
        directory: &str,
    ) -> Result<bool, String> {
        let Some(FileEndpoint::Remote {
            host_id: terminal_host_id,
            ..
        }) = self.current_terminal_endpoint.as_ref()
        else {
            return Ok(false);
        };
        if terminal_host_id != host_id {
            return Err("The active terminal is bound to a different SSH host".to_owned());
        }

        let expected_directory = FileEndpoint::remote(host_id.clone(), directory)
            .map_err(|_| "The fixture SFTP directory path is invalid".to_owned())?;
        if !matches!(
            &expected_directory,
            FileEndpoint::Remote { path, .. } if path.as_str().starts_with('/')
        ) {
            return Err("The fixture SFTP directory path must be absolute".to_owned());
        }

        let panel = &self.panels[1];
        let FileEndpoint::Remote {
            host_id: panel_host_id,
            ..
        } = &panel.endpoint
        else {
            return Err("The SFTP pane is not bound to an SSH endpoint".to_owned());
        };
        if panel_host_id != host_id {
            return Err("The SFTP pane is bound to a different SSH host".to_owned());
        }
        if panel.loading || panel.requested_endpoint.is_some() {
            return Ok(false);
        }
        if let Some(error) = panel.directory_error.as_ref() {
            return Err(error.clone());
        }
        let Some(listing) = panel.listing.as_ref() else {
            return Ok(false);
        };
        let FileEndpoint::Remote {
            host_id: listing_host_id,
            ..
        } = &listing.directory
        else {
            return Err("The current file listing is not an SSH/SFTP listing".to_owned());
        };
        if listing_host_id != host_id {
            return Err("The current file listing belongs to a different SSH host".to_owned());
        }
        Ok(panel.endpoint == expected_directory && listing.directory == expected_directory)
    }

    /// 验收显式目录仅复用普通右侧导航与异步读取流程，并拒绝跨主机或相对路径。
    ///
    /// @author kongweiguang
    #[cfg(feature = "right-rail-acceptance")]
    pub(crate) fn right_rail_acceptance_open_directory(
        &mut self,
        host_id: &HostId,
        directory: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(FileEndpoint::Remote {
            host_id: terminal_host_id,
            ..
        }) = self.current_terminal_endpoint.as_ref()
        else {
            return Err("The active terminal is not bound to an SSH host".to_owned());
        };
        if terminal_host_id != host_id {
            return Err("The active terminal is bound to a different SSH host".to_owned());
        }

        let endpoint = FileEndpoint::remote(host_id.clone(), directory)
            .map_err(|_| "The fixture SFTP directory path is invalid".to_owned())?;
        if !matches!(
            &endpoint,
            FileEndpoint::Remote { path, .. } if path.as_str().starts_with('/')
        ) {
            return Err("The fixture SFTP directory path must be absolute".to_owned());
        }
        let FileEndpoint::Remote {
            host_id: panel_host_id,
            ..
        } = &self.panels[1].endpoint
        else {
            return Err("The SFTP pane is not bound to an SSH endpoint".to_owned());
        };
        if panel_host_id != host_id {
            return Err("The SFTP pane is bound to a different SSH host".to_owned());
        }

        let panel = &self.panels[1];
        let needs_navigation = panel.endpoint != endpoint
            || (!panel.loading
                && panel
                    .listing
                    .as_ref()
                    .map(|listing| listing.directory != endpoint)
                    .unwrap_or(true));
        if needs_navigation {
            self.open_endpoint_on_side(1, endpoint, cx);
        }
        Ok(())
    }

    /// 清除旧文件系统的清单和表单、取消根 provider，并推进代次拒收迟到回执。
    /// 已提交名称、权限和删除操作继续持有 busy 到真实回执；撤销展示不能假装后台操作已结束。
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_compact_target(&mut self, cx: &mut Context<Self>) {
        self.restored_file_browser_endpoint = None;
        self.terminal_directory_follow_generation = None;
        self.directory_navigation_generations[1] =
            self.directory_navigation_generations[1].wrapping_add(1);
        let panel = &mut self.panels[1];
        panel.cancel_root_request_cancellation();
        panel.generation = panel.generation.wrapping_add(1);
        panel.loading = false;
        panel.directory_error = None;
        panel.failed_directory = None;
        panel.requested_endpoint = None;
        panel.set_listing(None);
        panel.selected = None;
        panel.selection.clear();
        panel.keyboard_focus.clear();
        panel.pending_selection = None;
        panel.tree.cancel_pending_requests();
        self.bookmark_gate.cancel();
        self.bookmarks.clear();
        self.bookmarks_target = None;
        self.bookmark_request_target = None;
        self.bookmark_error = None;
        self.bookmark_error_target = None;
        self.delete_confirmation = None;
        self.name_action = None;
        self.name_action_side = None;
        self.name_action_target = None;
        self.permission_dialog_target = None;
        self.permissions.reset_selection();
        self.status = None;
        self.cancel_transfer_preparation_for_side(1, cx);
    }

    /// 避免 Root 每次 render 都重复清理已失效的文件目标和推进请求代次。
    ///
    /// @author kongweiguang
    pub(super) fn compact_target_is_cleared(&self) -> bool {
        let panel = &self.panels[1];
        self.current_terminal_endpoint.is_none()
            && self.external_target_lease.is_none()
            && !panel.loading
            && panel.directory_error.is_none()
            && panel.listing.is_none()
            && panel.selected.is_none()
            && panel.selection == selection::FileSelection::default()
            && panel.pending_selection.is_none()
            && self.bookmarks.is_empty()
            && self.bookmarks_target.is_none()
            && self.bookmark_request_target.is_none()
            && self.bookmark_error.is_none()
            && self.bookmark_error_target.is_none()
            && self.delete_confirmation.is_none()
            && self.name_action.is_none()
            && self.permission_dialog_target.is_none()
            && self.status.is_none()
    }

    /// 重复收到同一失效租约时保留首次错误，但不反复失效请求或通知重绘。
    ///
    /// @author kongweiguang
    pub(super) fn compact_target_error_is_current(&self, message: &str) -> bool {
        self.current_terminal_endpoint.is_none()
            && self.external_target_lease.is_none()
            && self.panels[1].listing.is_none()
            && !self.panels[1].loading
            && self.status.as_deref() == Some(message)
    }

    /// 目标身份切换时统一推进动效代次，避免宿主切换与分屏换目录各自维护一套门禁。
    /// 只有紧凑右栏保留等待；中央文件工作区和其他挂载直接落位。
    /// 等待同时登记将读取的目标端点：此时面板 endpoint 尚未切换到新目标，
    /// 不能从面板状态推断，必须由调用方显式传入，否则等待会被自己的读取撤销。
    ///
    /// @author kongweiguang
    pub(super) fn begin_target_data_entrance(
        &mut self,
        armed_target: FileEndpoint,
        cx: &mut Context<Self>,
    ) {
        let arm_entrance = self.compact_layout && !self.file_workspace_layout;
        self.data_entrance.target_changed(
            arm_entrance,
            self.data_motion_allowed(cx.reduce_motion()),
            Instant::now(),
        );
        self.data_entrance_request =
            (arm_entrance && self.data_entrance.awaiting_result()).then_some(armed_target);
    }

    /// 目标失效、租约拒绝或普通跟随读取前撤销等待中的入场，避免旧 epoch 的迟到成功
    /// 或随后的普通刷新借用分屏切换的入场补播。只调整视觉生命周期，不触碰 SFTP
    /// 租约、目录请求或已入队传输。
    ///
    /// @author kongweiguang
    pub(super) fn disarm_target_data_entrance(&mut self, cx: &mut Context<Self>) {
        self.data_entrance.target_changed(
            false,
            self.data_motion_allowed(cx.reduce_motion()),
            Instant::now(),
        );
        self.data_entrance_request = None;
    }

    /// 目标未变化时延续同一份等待并迁移到新读取的代次；其它端点的新读取立即撤销。
    /// 判断只依据武装端点本身：失败重试读取 failed_directory，而面板 endpoint
    /// 仍停留在旧已提交目录，不能拿面板端点做等价判断。
    ///
    /// @author kongweiguang
    pub(super) fn track_data_entrance_request(&mut self, endpoint: &FileEndpoint) {
        let continues_armed_request = self.data_entrance.awaiting_result()
            && self.data_entrance_request.as_ref() == Some(endpoint);
        if !continues_armed_request {
            // 撤销等待并同步清掉播放资格：手动导航或异端刷新不得借用，
            // 残留的死武装也不会被之后无关的成功结果意外消费。
            self.data_entrance.target_changed(
                false,
                self.data_entrance.allows_motion(),
                Instant::now(),
            );
            self.data_entrance_request = None;
        }
    }

    /// 读取当前面板实际启动的数据入场次数，供遥测与回归验证使用。
    ///
    /// @author kongweiguang
    pub fn started_entrances(&self) -> usize {
        self.started_entrances
    }

    /// 决定是否允许播放入场动效；应用内 reduce_motion 始终优先于可选系统覆盖。
    ///
    /// @author kongweiguang
    pub(super) fn data_motion_allowed(&self, reduce_motion: bool) -> bool {
        if reduce_motion {
            return false;
        }
        if let Some(allowed) = self.motion_override {
            return allowed;
        }
        motion_allowed(false)
    }

    /// 无法把临时 SSH lease 绑定到当前 endpoint 时撤销旧目标并保留就地诊断。
    ///
    /// @author kongweiguang
    pub(super) fn reject_compact_target_lease(&mut self, cx: &mut Context<Self>) {
        let message = locale::text(
            "当前文件目标与连接租约不匹配。",
            "The file target does not match its connection lease.",
        )
        .to_string();
        if self.compact_target_error_is_current(&message) {
            return;
        }
        self.compact_context = CompactFilesContext::Unavailable;
        self.current_terminal_endpoint = None;
        self.current_terminal_binding = None;
        self.external_target_lease = None;
        self.disarm_target_data_entrance(cx);
        self.invalidate_compact_target(cx);
        self.status = Some(message);
        cx.notify();
    }

    /// 紧凑文件栏仅在浏览器仍属于 Root 当前精确终端文件系统时可操作。
    ///
    /// @author kongweiguang
    pub(super) fn compact_target_is_available(&self) -> bool {
        !matches!(self.compact_context, CompactFilesContext::Unavailable)
            && self
                .current_terminal_endpoint
                .as_ref()
                .is_some_and(|current| endpoint_same_filesystem(current, &self.panels[1].endpoint))
    }

    /// 已弹出的行菜单只对创建它时的面板代次生效，防止切主机后迟到点击写入新目标。
    ///
    /// @author kongweiguang
    pub(super) fn browser_action_snapshot_is_current(
        &self,
        side: usize,
        generation: u64,
        endpoint: &FileEndpoint,
    ) -> bool {
        let Some(panel) = self.panels.get(side) else {
            return false;
        };
        panel.generation == generation
            && &panel.endpoint == endpoint
            && (!self.compact_layout || self.compact_target_is_available())
    }

    /// 写入回执绑定导航身份，同目录刷新不使其失效；离开再返回同一路径仍拒绝旧回执。
    ///
    /// @author kongweiguang
    pub(super) fn file_action_directory_is_current(
        &self,
        side: usize,
        generation: u64,
        directory: &FileEndpoint,
    ) -> bool {
        self.panels.get(side).is_some_and(|panel| {
            panel.endpoint == *directory
                && self.directory_navigation_generations[side] == generation
                && panel
                    .requested_endpoint
                    .as_ref()
                    .is_none_or(|requested| requested == directory)
        })
    }

    /// 读取错误保留在目录 owner，渲染按当前侧派生；业务反馈无需依靠翻译后的文本猜测来源。
    ///
    /// @author kongweiguang
    pub(super) fn visible_operation_status(&self) -> Option<&str> {
        if let Some(status) = self.status.as_deref() {
            return Some(status);
        }
        // 列表已用内联错误卡展示同一失败时底栏不再复述，重试只出现一次；无法渲染列表
        // （未绑定终端目标）或保留旧清单时，底栏仍补位并提供原位重试。
        if self.directory_error_is_inline() {
            return None;
        }
        let side = if self.compact_layout {
            1
        } else {
            self.active_side
        };
        self.panels[side].directory_error.as_deref()
    }

    /// 目录错误是否已由列表内联卡片展示；与 `render_browser` 的错误卡判定保持同一条件。
    ///
    /// @author kongweiguang
    pub(super) fn directory_error_is_inline(&self) -> bool {
        let side = if self.compact_layout {
            1
        } else {
            self.active_side
        };
        let panel = &self.panels[side];
        if panel.directory_error.is_none() || panel.listing.is_some() {
            return false;
        }
        if self.compact_layout {
            self.compact_target_is_available()
        } else {
            !(self.host_picker.enabled && self.host_picker.target_unselected[side])
        }
    }

    /// 新导航只撤销该侧的旧表单与回执展示资格；在途任务继续独占 busy，直到真实回执收尾。
    ///
    /// @author kongweiguang
    pub(super) fn invalidate_file_action_presentation(&mut self, side: usize) {
        self.directory_navigation_generations[side] =
            self.directory_navigation_generations[side].wrapping_add(1);
        self.status = None;
        self.status_details_expanded = false;
        if self.name_action_side == Some(side) {
            self.name_action = None;
            self.name_action_side = None;
            self.name_action_target = None;
        }
        if self
            .permission_dialog_target
            .as_ref()
            .is_some_and(|(owner, _)| *owner == side)
        {
            self.permission_dialog_target = None;
            self.permissions.reset_selection();
        }
        self.delete_confirmation = None;
    }

    /// 切换语言时只更新已有输入的提示，不重建实体或覆盖用户正在编辑的路径和名称草稿。
    ///
    /// @author kongweiguang
    pub fn refresh_locale(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for panel in &self.panels {
            if let Some(input) = panel.path_input.as_ref() {
                input.update(cx, |state, cx| {
                    state.set_placeholder(
                        locale::text("输入目录路径", "Enter a directory path"),
                        window,
                        cx,
                    )
                });
            }
        }
        if let Some(input) = self.name_input.as_ref() {
            input.update(cx, |state, cx| {
                state.set_placeholder(
                    locale::text("新文件夹名称 / 重命名", "Folder name / rename"),
                    window,
                    cx,
                )
            });
        }
        self.host_picker.refresh_locale(window, cx);
        if let Some(input) = self.permissions.input.as_ref() {
            input.update(cx, |state, cx| {
                state.set_placeholder(
                    locale::text("八进制权限，例如 0755", "Octal mode, e.g. 0755"),
                    window,
                    cx,
                )
            });
        }
        cx.notify();
    }
}

impl EventEmitter<OpenFileRequested> for FilesPane {}
impl EventEmitter<OpenDirectoryInWorkspaceRequested> for FilesPane {}
impl EventEmitter<FileWorkspaceDirectoryChanged> for FilesPane {}
impl EventEmitter<FilesPaneEvent> for FilesPane {}
impl EventEmitter<ActivateEditorFileRequested> for FilesPane {}
impl EventEmitter<SftpHostRequested> for FilesPane {}
impl EventEmitter<CreateSftpHostRequested> for FilesPane {}

#[cfg(test)]
#[path = "../../../tests/unit/files_transfer_completion_refresh.rs"]
mod transfer_completion_refresh_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_initial_remote_binding.rs"]
mod initial_remote_binding_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_transfer_conflicts.rs"]
mod transfer_conflict_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_action_support.rs"]
pub(crate) mod action_test_support;

#[cfg(test)]
#[path = "../../../tests/unit/files_action_regressions.rs"]
mod action_regression_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_transfer_interactions.rs"]
mod transfer_interaction_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_dialog_interactions.rs"]
mod dialog_interaction_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_root_request_cancellation.rs"]
mod root_request_cancellation_tests;

#[cfg(test)]
#[path = "../../../tests/unit/files_data_entrance.rs"]
mod data_entrance_tests;

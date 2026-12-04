//! 工作区标签与真实资源关闭协调；仅在资源回执后提交 reducer 候选。
//!
//! @author kongweiguang

use gpui_kit::{
    AppContext as _, Context, FocusHandle, SharedString, Window, component::WindowExt as _,
};
use kerminal_application::platform::external_launch::ExternalTargetLease;
use kerminal_application::sessions::{
    DEFAULT_SESSION_CLOSE_BUDGET, SessionDeadline, UiSessionBinding,
};
use kerminal_application::transfers::{TransferOrigin, TransferService};
use kerminal_application::workspace::WorkspaceSessionTab;
use kerminal_domain::{
    files::FileEndpoint,
    identity::{PaneId, SessionId, TabId},
    sessions::{SessionOwner, SessionTarget, TerminalSize},
    workspace::TerminalLayoutNode,
};
use tokio_util::sync::CancellationToken;

/// 资源 descriptor 保留 pane/tab 的持久身份，队列来源与 descriptor 分开核对。
#[derive(Clone, Debug, PartialEq)]
struct TransferCloseTarget {
    origin: TransferOrigin,
    descriptor: TransferCloseDescriptor,
}

/// 终端来源由 PaneId 唯一定位，但仍携带父 Tab descriptor 验证 pane 未被布局替换。
#[derive(Clone, Debug, PartialEq)]
enum TransferCloseDescriptor {
    Tab(WorkspaceSessionTab),
    Pane {
        tab: WorkspaceSessionTab,
        pane_id: PaneId,
    },
}

/// 异步核对后沿原始用户事件或 controller 资源操作继续；可选的大型焦点票据盒装，避免撑大普通事件。
#[derive(Clone, Debug)]
enum PendingTransferCloseAction {
    WorkspaceEvent(WorkspaceTabEvent),
    ResourceOperation {
        operation: WorkspaceResourceOperation,
        close_focus: Option<Box<CloseSurvivorFocusIntent>>,
        close_tab_focus: Option<CloseTabFocusIntent>,
    },
}

/// 关闭确认前冻结全部待查来源；迟到查询不能应用到替换后的 pane/tab。
#[derive(Clone, Debug)]
pub(super) struct PendingTransferCloseGuard {
    generation: u64,
    action: PendingTransferCloseAction,
    targets: Vec<TransferCloseTarget>,
}

impl PendingTransferCloseGuard {
    /// 关闭请求按来源及完整 descriptor 快照校验；标签被替换或请求换代时丢弃迟到回执。
    ///
    /// @author kongweiguang
    fn new(
        generation: u64,
        action: PendingTransferCloseAction,
        targets: Vec<TransferCloseTarget>,
    ) -> Self {
        Self {
            generation,
            action,
            targets,
        }
    }

    /// 代次及每个来源的完整持久身份必须同时匹配；pane 还须仍属于原 layout。
    ///
    /// @author kongweiguang
    fn is_current(&self, generation: u64, current_tabs: &[WorkspaceSessionTab]) -> bool {
        self.generation == generation
            && self.targets.iter().all(|target| match &target.descriptor {
                TransferCloseDescriptor::Tab(expected) => {
                    current_tabs.iter().any(|current| current == expected)
                }
                TransferCloseDescriptor::Pane { tab, pane_id } => {
                    current_tabs.iter().any(|current| {
                        current == tab
                            && current
                                .terminal_layout()
                                .is_some_and(|layout| layout.contains_pane(pane_id))
                    })
                }
            })
    }
}

/// 将关闭目标内每种持久文件来源映射到稳定 TransferOrigin，临时工作台不进入工作区快照。
///
/// @author kongweiguang
fn transfer_close_targets_for_tab(tab: &WorkspaceSessionTab) -> Vec<TransferCloseTarget> {
    match tab {
        WorkspaceSessionTab::Terminal { layout, .. } => layout
            .pane_ids()
            .into_iter()
            .map(|pane_id| TransferCloseTarget {
                origin: TransferOrigin::TerminalPane(pane_id.clone()),
                descriptor: TransferCloseDescriptor::Pane {
                    tab: tab.clone(),
                    pane_id,
                },
            })
            .collect(),
        WorkspaceSessionTab::SftpTransfer { .. } => vec![TransferCloseTarget {
            origin: TransferOrigin::SftpWorkspace(tab.id().clone()),
            descriptor: TransferCloseDescriptor::Tab(tab.clone()),
        }],
        WorkspaceSessionTab::FileWorkspace { id, state, .. } => {
            super::workspace_files::workspace_origins(id, state)
                .into_iter()
                .map(|origin| TransferCloseTarget {
                    origin,
                    descriptor: TransferCloseDescriptor::Tab(tab.clone()),
                })
                .collect()
        }
        WorkspaceSessionTab::WorkspaceFile { .. } => vec![TransferCloseTarget {
            origin: TransferOrigin::WorkspaceFile(tab.id().clone()),
            descriptor: TransferCloseDescriptor::Tab(tab.clone()),
        }],
        WorkspaceSessionTab::Extension { .. } | WorkspaceSessionTab::Unsupported { .. } => {
            Vec::new()
        }
    }
}

/// 批次按点击时捕获的目标集合收集 TerminalPane、SFTP 与 WorkspaceFile 来源。
///
/// @author kongweiguang
fn transfer_close_targets_for_event(
    event: &WorkspaceTabEvent,
    tabs: &[WorkspaceSessionTab],
    workbench_tab_id: &TabId,
) -> Vec<TransferCloseTarget> {
    let ids = match event {
        WorkspaceTabEvent::Close(tab_id) => std::slice::from_ref(tab_id),
        WorkspaceTabEvent::CloseBatch(intent) => intent.tab_ids(),
        _ => return Vec::new(),
    };
    ids.iter()
        .filter(|id| *id != workbench_tab_id)
        .filter_map(|id| tabs.iter().find(|tab| tab.id() == id))
        .flat_map(transfer_close_targets_for_tab)
        .collect()
}

/// 独立资源操作也走同一来源门禁，覆盖单 pane 与非批量 CloseTab 的直接回执入口。
///
/// @author kongweiguang
fn transfer_close_targets_for_operation(
    operation: &WorkspaceResourceOperation,
    tabs: &[WorkspaceSessionTab],
) -> Vec<TransferCloseTarget> {
    match operation {
        WorkspaceResourceOperation::ClosePane {
            tab_id, pane_id, ..
        } => tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
            .filter(|tab| {
                tab.terminal_layout()
                    .is_some_and(|layout| layout.contains_pane(pane_id))
            })
            .map(|tab| TransferCloseTarget {
                origin: TransferOrigin::TerminalPane(pane_id.clone()),
                descriptor: TransferCloseDescriptor::Pane {
                    tab: tab.clone(),
                    pane_id: pane_id.clone(),
                },
            })
            .into_iter()
            .collect(),
        WorkspaceResourceOperation::CloseTab { tab, .. } => {
            transfer_close_targets_for_tab(tab.as_ref())
        }
        WorkspaceResourceOperation::CreatePane { .. } => Vec::new(),
    }
}

/// 保留来源顺序并逐个读取 application owner；共享 cancellation token 贯穿整批预检。
///
/// @author kongweiguang
async fn query_transfer_close_blockers(
    transfers: &TransferService,
    targets: &[TransferCloseTarget],
    cancellation: &CancellationToken,
) -> kerminal_application::AppResult<Vec<TransferCloseTarget>> {
    let mut blockers = Vec::new();
    for target in targets {
        if transfers
            .origin_has_close_blockers(&target.origin, cancellation.clone())
            .await?
        {
            blockers.push(target.clone());
        }
    }
    Ok(blockers)
}

/// 退出路径、缺少传输服务或没有可查来源时不建立关闭门禁。
///
/// @author kongweiguang
fn should_start_transfer_close_guard(
    host_shutdown_requested: bool,
    transfer_service_available: bool,
    target_count: usize,
) -> bool {
    !host_shutdown_requested && transfer_service_available && target_count > 0
}

/// 将一份 application 查询结果转换为唯一的关闭决策；查询错误和任一 blocker 都不允许回投。
///
/// @author kongweiguang
fn transfer_close_guard_decision(
    result: kerminal_application::AppResult<Vec<TransferCloseTarget>>,
) -> TransferCloseGuardDecision {
    match result {
        Ok(blockers) if blockers.is_empty() => TransferCloseGuardDecision::Allow,
        Ok(blockers) => TransferCloseGuardDecision::Blocked(blockers),
        Err(error) => TransferCloseGuardDecision::QueryFailed(error),
    }
}

/// 批次只有零 blocker 才能应用；错误单独保留安全错误文案。
#[derive(Debug)]
enum TransferCloseGuardDecision {
    Allow,
    Blocked(Vec<TransferCloseTarget>),
    QueryFailed(kerminal_application::AppError),
}

use kerminal_terminal::snapshot::RenderSnapshot;
use std::{collections::HashMap, future::Future, time::Duration};

use super::{
    CenterPanel, PendingPaneFocusIntent, RootView, keybinding_focus, keybindings,
    logical_input_modal_blocked,
    session_queue::QueueDropSummary,
    workspace_orphan_cleanup::OrphanCleanupCompletion,
    workspace_runtime::{OrphanCleanupInput, RuntimePanePhase, WorkspaceRuntime},
};
use crate::features::{
    workspace_controller::{
        WorkspaceController, WorkspaceControllerEffect, WorkspaceResourceOperation,
        WorkspaceRestoreFailure, WorkspaceRestoreItemId, WorkspaceRestoreStatus,
    },
    workspace_panes::SplitCandidatePreview,
    workspace_tabs::{
        WorkspaceCloseBatchIntent, WorkspaceTabCloseConfirmationFocusPhase,
        WorkspaceTabCloseConfirmationFocusTarget, WorkspaceTabEvent,
        partition_transient_tabs_close_batch, workspace_tab_event_targets,
    },
};

/// 只有 Activate 被 reducer 接受时才允许 Root 同步可见 pane；拒绝、未就绪和资源操作都必须闭合导航门禁。
///
/// @author kongweiguang
pub(super) fn workspace_tab_activation_accepted<E>(
    event: &WorkspaceTabEvent,
    result: Option<&Result<WorkspaceControllerEffect, E>>,
) -> bool {
    matches!(event, WorkspaceTabEvent::Activate(_))
        && matches!(
            result,
            Some(Ok(
                WorkspaceControllerEffect::Unchanged | WorkspaceControllerEffect::Changed { .. }
            ))
        )
}

/// 分屏创建占用 reducer 唯一资源槽时保留原始关闭目标，避免并发事件覆盖用户意图。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum WorkspaceDeferredCloseIntent {
    Pane { tab_id: TabId, pane_id: PaneId },
    Tab { tab_id: TabId },
    Batch(WorkspaceCloseBatchIntent),
}

/// 重复事件保持幂等；较晚的不同目标不得替换最先保存的关闭意图。
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WorkspaceDeferredCloseRequest {
    Stored,
    Duplicate,
    AlreadyPending,
}

impl WorkspaceDeferredCloseIntent {
    /// 只把创建源、候选 pane 或其所属 Tab 的关闭关联到 split，避免误取消其它工作区操作。
    ///
    /// @author kongweiguang
    pub(super) fn targets_split(
        &self,
        split_tab_id: &TabId,
        source_pane_id: &PaneId,
        candidate_pane_id: &PaneId,
    ) -> bool {
        match self {
            Self::Pane { tab_id, pane_id } => {
                tab_id == split_tab_id
                    && (pane_id == source_pane_id || pane_id == candidate_pane_id)
            }
            Self::Tab { tab_id } => tab_id == split_tab_id,
            Self::Batch(intent) => intent.tab_ids().contains(split_tab_id),
        }
    }
}

/// 只有关闭目标确实是已提交布局中的唯一 pane 才进入关闭 Tab 确认门禁。
/// 候选分屏尚未提交到该树，不能被它的 pane 数量误认成最后一个原有 pane。
///
/// @author kongweiguang
pub(super) fn is_last_committed_workspace_pane(
    layout: Option<&TerminalLayoutNode>,
    pane_id: &PaneId,
) -> bool {
    layout.is_some_and(|layout| {
        let pane_ids = layout.pane_ids();
        pane_ids.len() == 1 && pane_ids.first() == Some(pane_id)
    })
}

/// 关闭意图重放时，已取消的候选 pane 已从 runtime 移除；将该精确 stale close 视为已满足。
///
/// @author kongweiguang
pub(super) fn is_removed_uncommitted_workspace_pane(
    layout: Option<&TerminalLayoutNode>,
    runtime_has_pane: bool,
    pane_id: &PaneId,
) -> bool {
    !runtime_has_pane && !layout.is_some_and(|layout| layout.contains_pane(pane_id))
}

/// 创建/取消分屏的过渡文案在候选退役或自动丢弃后不再对应可操作对象；
/// 集中判定避免两处收尾逻辑各写一份中英文列表。
///
/// @author kongweiguang
fn is_split_creation_status(status: &str) -> bool {
    matches!(
        status,
        "正在创建分屏终端…"
            | "Creating split terminal…"
            | "正在取消分屏创建；收到资源清理回执后继续关闭。"
            | "Cancelling split creation; close will continue after its cleanup receipt."
    )
}

/// 在既有 pane→操作映射项中合并准入、取消和关闭焦点意图，不另建队列或状态机。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct WorkspaceResourceOperationEntry {
    operation_id: String,
    cancel_requested: bool,
    deferred_close: Option<WorkspaceDeferredCloseIntent>,
    split_measured_layout_generation: Option<u64>,
    close_focus: Option<CloseSurvivorFocusIntent>,
    close_tab_focus: Option<CloseTabFocusIntent>,
}

impl WorkspaceResourceOperationEntry {
    /// 新 reducer 操作从未测量、未取消且无焦点票据状态开始，避免继承前一代 pane 的清理状态。
    ///
    /// @author kongweiguang
    pub(super) fn new(operation_id: String) -> Self {
        Self {
            operation_id,
            cancel_requested: false,
            deferred_close: None,
            split_measured_layout_generation: None,
            close_focus: None,
            close_tab_focus: None,
        }
    }

    /// 失败分屏转入 ClosePane 时继承原关闭意图与焦点票据：只有真实资源关闭成功后才交出票据，
    /// 关闭失败仍由同一 entry 保留重试入口，期间 cancel_requested 禁止重新准入。
    ///
    /// @author kongweiguang
    pub(super) fn new_deferred_close(
        operation_id: String,
        intent: WorkspaceDeferredCloseIntent,
        close_focus: Option<CloseSurvivorFocusIntent>,
        close_tab_focus: Option<CloseTabFocusIntent>,
    ) -> Self {
        Self {
            operation_id,
            cancel_requested: true,
            deferred_close: Some(intent),
            split_measured_layout_generation: None,
            close_focus,
            close_tab_focus,
        }
    }

    /// 只读暴露操作身份，供 controller 与异步回执做精确匹配。
    ///
    /// @author kongweiguang
    pub(super) fn operation_id(&self) -> &str {
        &self.operation_id
    }

    /// 区分关闭到达前是否已有真实布局测量准入，以决定撤销占位或等待资源 ACK；
    /// 已测量但恢复任务结束失败的空白候选不再等待回执。
    ///
    /// @author kongweiguang
    pub(super) fn split_measurement_started(&self) -> bool {
        self.split_measured_layout_generation.is_some()
    }

    /// 仅允许精确且未取消的操作记录一次测量准入，迟到事件不能复活已取消 split。
    ///
    /// @author kongweiguang
    pub(super) fn try_admit_split_measurement(
        &mut self,
        operation_id: &str,
        layout_generation: u64,
    ) -> bool {
        if self.operation_id != operation_id
            || self.cancel_requested
            || self.split_measured_layout_generation.is_some()
        {
            return false;
        }
        self.split_measured_layout_generation = Some(layout_generation);
        true
    }

    /// 只重置同一失败操作的测量标记；调用方须先确认无 session、orphan 与取消意图。
    ///
    /// @author kongweiguang
    pub(super) fn reset_split_measurement_for_retry(&mut self, operation_id: &str) -> bool {
        if self.operation_id != operation_id
            || self.cancel_requested
            || self.deferred_close.is_some()
        {
            return false;
        }
        self.split_measured_layout_generation = None;
        true
    }

    /// 在同一 entry 中关闭测量门并保留首个关闭目标，避免第二份 map 与主状态分叉。
    ///
    /// @author kongweiguang
    pub(super) fn defer_close(
        &mut self,
        intent: WorkspaceDeferredCloseIntent,
    ) -> WorkspaceDeferredCloseRequest {
        match self.deferred_close.as_ref() {
            Some(existing) if existing == &intent => WorkspaceDeferredCloseRequest::Duplicate,
            Some(_) => WorkspaceDeferredCloseRequest::AlreadyPending,
            None => {
                self.cancel_requested = true;
                self.deferred_close = Some(intent);
                WorkspaceDeferredCloseRequest::Stored
            }
        }
    }

    /// 同一 split owner 首次接收关闭时一起保存 pane 与 tab 的原焦点票据，重复请求不能升级票据。
    ///
    /// @author kongweiguang
    fn defer_close_with_focus_tickets(
        &mut self,
        intent: WorkspaceDeferredCloseIntent,
        close_focus: Option<CloseSurvivorFocusIntent>,
        close_tab_focus: Option<CloseTabFocusIntent>,
    ) -> WorkspaceDeferredCloseRequest {
        let request = self.defer_close(intent);
        if request == WorkspaceDeferredCloseRequest::Stored {
            self.close_focus = close_focus;
            self.close_tab_focus = close_tab_focus;
        }
        request
    }

    /// 标签级关闭命中失败 ClosePane 时，把 Tab 意图与首个焦点票据挂到该 pane 的 entry；
    /// 已有其它意图（例如先前关闭分屏候选）时保留原意图但仍允许重试，不能覆盖用户原始目标。
    ///
    /// @author kongweiguang
    fn retain_tab_close_after_failed_pane(
        &mut self,
        operation_id: &str,
        tab_id: &TabId,
        close_tab_focus: Option<CloseTabFocusIntent>,
    ) -> bool {
        if self.operation_id != operation_id {
            return false;
        }
        let intent = WorkspaceDeferredCloseIntent::Tab {
            tab_id: tab_id.clone(),
        };
        match self.deferred_close.as_ref() {
            Some(existing) if existing == &intent => {}
            // 原关闭意图优先；本次标签关闭只负责重试同一 ClosePane，成功后仍按原意图重放。
            Some(_) => return true,
            None => {
                self.cancel_requested = true;
                self.deferred_close = Some(intent);
            }
        }
        if self.close_tab_focus.is_none() {
            self.close_tab_focus = close_tab_focus;
        }
        true
    }

    /// Restore 已有 Close operation 时仅借用同一 pane→entry 保留首个来源，不改变取消、资源 ACK 或测量状态。
    ///
    /// @author kongweiguang
    fn retain_restore_close_focus(
        &mut self,
        operation_id: &str,
        close_focus: Option<CloseSurvivorFocusIntent>,
    ) -> bool {
        if self.operation_id != operation_id
            || self.cancel_requested
            || self.deferred_close.is_some()
            || self.close_focus.is_some()
            || close_focus.is_none()
        {
            return false;
        }
        self.close_focus = close_focus;
        true
    }

    /// Restore 等待期间为 terminal tab 关闭保留独立导航票据，不与 pane survivor 焦点资料混用。
    ///
    /// @author kongweiguang
    fn retain_restore_close_tab_focus(
        &mut self,
        operation_id: &str,
        close_tab_focus: Option<CloseTabFocusIntent>,
    ) -> bool {
        if self.operation_id != operation_id
            || self.cancel_requested
            || self.deferred_close.is_some()
            || self.close_tab_focus.is_some()
            || close_tab_focus.is_none()
        {
            return false;
        }
        self.close_tab_focus = close_tab_focus;
        true
    }

    /// 暴露取消事实但不转移其所有权，避免 UI 再维护独立取消表。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_requested(&self) -> bool {
        self.cancel_requested
    }

    /// 一次性取得 deferred close 的原始目标及两类独立焦点票据，防止 ACK 回放时重捕获较新的用户焦点。
    ///
    /// @author kongweiguang
    fn take_deferred_close_after_cleanup_with_focus(
        &mut self,
        operation_id: &str,
        cleanup_confirmed: bool,
    ) -> Option<(
        WorkspaceDeferredCloseIntent,
        Option<CloseSurvivorFocusIntent>,
        Option<CloseTabFocusIntent>,
    )> {
        if self.operation_id != operation_id || !self.cancel_requested || !cleanup_confirmed {
            return None;
        }
        self.deferred_close
            .take()
            .map(|intent| (intent, self.close_focus.take(), self.close_tab_focus.take()))
    }
}

#[derive(Clone)]
enum WorkspaceCloseResource {
    Pane(PaneId),
    Orphan { generation: u64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RestoreCloseAction {
    WaitForAcknowledgement,
    CloseSession,
    RemoveEmptyPane,
    Reject,
}

/// 只有已准入的恢复才等待资源回执；未显示且从未准入的占位没有可等待的任务。
/// 已取消的准入仍算在途，不能从 token 不再 current 推断资源已经收尾。
///
/// @author kongweiguang
fn restore_close_action(
    phase: RuntimePanePhase,
    has_session: bool,
    has_restore_admission: bool,
) -> RestoreCloseAction {
    match phase {
        RuntimePanePhase::RestorePending if !has_session && !has_restore_admission => {
            RestoreCloseAction::RemoveEmptyPane
        }
        RuntimePanePhase::RestorePending => RestoreCloseAction::WaitForAcknowledgement,
        RuntimePanePhase::Ready | RuntimePanePhase::CloseFailed if has_session => {
            RestoreCloseAction::CloseSession
        }
        RuntimePanePhase::RestoreFailed if !has_session => RestoreCloseAction::RemoveEmptyPane,
        RuntimePanePhase::Closing => RestoreCloseAction::Reject,
        _ if has_session => RestoreCloseAction::Reject,
        _ => RestoreCloseAction::RemoveEmptyPane,
    }
}

/// 关闭撤销的是尚未准入的恢复意图，不是伪造资源 ACK；两份既有投影必须同时变为可重试失败。
/// 混合标签的真实 close 若失败，此占位不会因取消墓碑而永远等待不存在的任务。
///
/// @author kongweiguang
fn cancel_unadmitted_restore_for_close(
    runtime: &mut WorkspaceRuntime,
    controller: &mut WorkspaceController,
    pane_id: &PaneId,
) -> bool {
    let item_id = WorkspaceRestoreItemId::Pane(pane_id.clone());
    if !runtime.pane(pane_id).is_some_and(|pane| {
        pane.phase == RuntimePanePhase::RestorePending && pane.session_id.is_none()
    }) || controller.restore_status(&item_id) != Some(WorkspaceRestoreStatus::Pending)
    {
        return false;
    }
    if runtime.mark_restore_failed(pane_id).is_err() {
        return false;
    }
    controller
        .record_restore_result(item_id, Err(WorkspaceRestoreFailure::Cancelled))
        .is_ok()
}

#[derive(Clone)]
struct SessionCloseRequest {
    resource: WorkspaceCloseResource,
    session_id: SessionId,
    owner: CleanupOwnerSnapshot,
}

/// Async close 回执可能迟到；它自带原始资源资料，不能从已经换代的 pane 猜 owner。
#[derive(Clone)]
struct CleanupOwnerSnapshot {
    tab_id: TabId,
    pane_id: PaneId,
    target: Option<SessionTarget>,
    size: TerminalSize,
    snapshot: Option<RenderSnapshot>,
    external_lease: Option<ExternalTargetLease>,
    transient: bool,
}

/// 只携带本次关闭前的用户焦点意图和完整幸存 binding；持有旧焦点句柄只用于核对，不延长 session 生命周期。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CloseSurvivorFocusIntent {
    focus: PendingPaneFocusIntent,
    binding: UiSessionBinding,
}

/// 活动 terminal tab 关闭只保留导航/焦点代次与可比较句柄，不持有 session 或重连所有权。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CloseTabFocusIntent {
    tab_id: TabId,
    navigation_generation: u64,
    pane_focus_generation: u64,
    expected_focus: Option<FocusHandle>,
    closing_pane_focus: Option<FocusHandle>,
    closing_search_focus: Option<FocusHandle>,
}

/// 确认框前的焦点快照按请求代次保存；`None` 也表示已捕获但不具备交接资格。
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingCloseTabConfirmationFocus {
    request_id: u64,
    tab_id: TabId,
    focus: Option<CloseTabFocusIntent>,
    confirmed: bool,
}

/// 批量关闭确认前的焦点快照只对原始固定目标集和请求代次有效。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingCloseBatchConfirmationFocus {
    request_id: u64,
    intent: WorkspaceCloseBatchIntent,
    target_tab_id: Option<TabId>,
    focus: Option<CloseTabFocusIntent>,
    confirmed: bool,
}

impl PendingCloseBatchConfirmationFocus {
    /// 即使捕获时没有合格终端焦点，也保留请求身份，防止 ACK 或重试时按新焦点补造票据。
    ///
    /// @author kongweiguang
    pub(super) fn new(
        request_id: u64,
        intent: WorkspaceCloseBatchIntent,
        target_tab_id: Option<TabId>,
        focus: Option<CloseTabFocusIntent>,
    ) -> Self {
        let target_tab_id = target_tab_id.filter(|tab_id| intent.tab_ids().contains(tab_id));
        let focus = target_tab_id
            .as_ref()
            .and(focus)
            .filter(|focus| Some(&focus.tab_id) == target_tab_id.as_ref());
        Self {
            request_id,
            intent,
            target_tab_id,
            focus,
            confirmed: false,
        }
    }

    /// 只有相同代次和固定 intent 的弹框回执可以改变请求状态。
    ///
    /// @author kongweiguang
    pub(super) fn confirm(&mut self, request_id: u64, intent: &WorkspaceCloseBatchIntent) -> bool {
        if self.request_id != request_id || self.intent != *intent {
            return false;
        }
        self.confirmed = true;
        true
    }

    /// 取消仅撤销当前精确请求，迟到取消不会触及更新的批次。
    ///
    /// @author kongweiguang
    pub(super) fn cancel(&self, request_id: u64, intent: &WorkspaceCloseBatchIntent) -> bool {
        self.request_id == request_id && self.intent == *intent
    }

    /// 批次事件只消费一次确认票据；`None` 焦点仍保留以防失败重试重新捕获。
    ///
    /// @author kongweiguang
    pub(super) fn take_confirmed(
        &mut self,
        request_id: u64,
        intent: &WorkspaceCloseBatchIntent,
    ) -> Option<(Option<TabId>, Option<CloseTabFocusIntent>)> {
        if !self.confirmed || self.request_id != request_id || self.intent != *intent {
            return None;
        }
        self.confirmed = false;
        Some((self.target_tab_id.take(), self.focus.take()))
    }
}

/// 跨越所有 CloseTab ACK 保留同一焦点来源；只在固定批次完整成功后允许 Root 交接。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingCloseBatchFocus {
    intent: WorkspaceCloseBatchIntent,
    target_tab_id: Option<TabId>,
    focus: Option<CloseTabFocusIntent>,
    target_closed: bool,
    consumed: bool,
}

impl PendingCloseBatchFocus {
    /// 过滤临时工作台后若原活动 tab 已不在目标集中，就撤销其焦点资格但仍保留批次身份。
    ///
    /// @author kongweiguang
    pub(super) fn new(
        intent: WorkspaceCloseBatchIntent,
        target_tab_id: Option<TabId>,
        focus: Option<CloseTabFocusIntent>,
    ) -> Self {
        let target_tab_id = target_tab_id.filter(|tab_id| intent.tab_ids().contains(tab_id));
        let focus = target_tab_id
            .as_ref()
            .and(focus)
            .filter(|focus| Some(&focus.tab_id) == target_tab_id.as_ref());
        Self {
            intent,
            target_tab_id,
            focus,
            target_closed: false,
            consumed: false,
        }
    }

    /// 失败及重试保持初始来源；只记录目标 tab 在本固定批次中真实成功提交。
    ///
    /// @author kongweiguang
    pub(super) fn note_tab_closed(&mut self, tab_id: &TabId) {
        if self.target_tab_id.as_ref() == Some(tab_id) {
            self.target_closed = true;
        }
    }

    /// 整批 ACK 完成时一次性消费原票据；目标未成功关闭或 intent 换代都不产生交接。
    ///
    /// @author kongweiguang
    pub(super) fn take_after_successful_batch(
        &mut self,
        intent: &WorkspaceCloseBatchIntent,
    ) -> Option<Option<CloseTabFocusIntent>> {
        if self.intent != *intent || self.consumed {
            return None;
        }
        self.consumed = true;
        Some(self.target_closed.then(|| self.focus.take()).flatten())
    }

    /// 同一失败批次只能复用首次捕获的来源，菜单重试的新焦点不能替换票据。
    ///
    /// @author kongweiguang
    fn matches_intent(&self, intent: &WorkspaceCloseBatchIntent) -> bool {
        self.intent == *intent
    }
}

impl PendingCloseTabConfirmationFocus {
    /// 新确认覆盖已取消或过期请求，焦点票据只对这一稳定 TabId 和代次有效。
    ///
    /// @author kongweiguang
    pub(super) fn new(request_id: u64, tab_id: TabId, focus: Option<CloseTabFocusIntent>) -> Self {
        Self {
            request_id,
            tab_id,
            focus,
            confirmed: false,
        }
    }

    /// 只有同一请求的确认回调能授权后续 Close 事件消费预弹层焦点。
    ///
    /// @author kongweiguang
    pub(super) fn confirm(&mut self, request_id: u64, tab_id: &TabId) -> bool {
        if self.request_id != request_id || self.tab_id != *tab_id {
            return false;
        }
        self.confirmed = true;
        true
    }

    /// 取消只清除同一确认请求，迟到的取消不能擦掉较新的票据。
    ///
    /// @author kongweiguang
    pub(super) fn cancel(&self, request_id: u64, tab_id: &TabId) -> bool {
        self.request_id == request_id && self.tab_id == *tab_id
    }

    /// Close 只消费已确认的完全匹配票据；内层 None 禁止 modal 中途重新捕获焦点。
    ///
    /// @author kongweiguang
    pub(super) fn take_confirmed(
        &mut self,
        request_id: u64,
        tab_id: &TabId,
    ) -> Option<Option<CloseTabFocusIntent>> {
        if !self.confirmed || self.request_id != request_id || self.tab_id != *tab_id {
            return None;
        }
        self.confirmed = false;
        Some(self.focus.take())
    }
}

/// Restore ACK 只移走精确 Close owner 的原始焦点资料；split 的取消状态和其它代次 entry 均保持原样。
///
/// @author kongweiguang
fn take_restore_close_focus(
    owners: &mut HashMap<PaneId, WorkspaceResourceOperationEntry>,
    pane_id: &PaneId,
    operation_id: &str,
) -> Option<CloseSurvivorFocusIntent> {
    let owner = owners.get(pane_id)?;
    if owner.operation_id() != operation_id
        || owner.cancel_requested
        || owner.deferred_close.is_some()
        || owner.close_focus.is_none()
    {
        return None;
    }
    owners.remove(pane_id)?.close_focus
}

/// Restore ACK 只消费同一 CloseTab owner 的首个焦点票据；失败、取消及旧操作代次不移除 entry。
///
/// @author kongweiguang
fn take_restore_close_tab_focus(
    owners: &mut HashMap<PaneId, WorkspaceResourceOperationEntry>,
    pane_id: &PaneId,
    operation_id: &str,
) -> Option<CloseTabFocusIntent> {
    let owner = owners.get(pane_id)?;
    if owner.operation_id() != operation_id
        || owner.cancel_requested
        || owner.deferred_close.is_some()
        || owner.close_tab_focus.is_none()
    {
        return None;
    }
    owners.remove(pane_id)?.close_tab_focus
}

/// 与 reducer 保持相同的 close 后 focused pane：关闭非当前 pane 不改变原焦点，绝不在回执时重新择邻。
///
/// @author kongweiguang
fn close_survivor_pane(
    layout: &TerminalLayoutNode,
    closing: &PaneId,
    focused: &PaneId,
) -> Option<PaneId> {
    if !layout.contains_pane(closing) || !layout.contains_pane(focused) {
        return None;
    }
    if focused == closing {
        layout.pane_ids().into_iter().find(|pane| pane != closing)
    } else {
        Some(focused.clone())
    }
}

/// 关闭回执不能选择新目标；用户导航、真实焦点、恢复代次和 session owner 任一改变都使原交接失效。
///
/// @author kongweiguang
fn close_survivor_focus_is_current(
    expected_generation: u64,
    current_generation: u64,
    focus_allowed_and_unchanged: bool,
    expected_binding: &UiSessionBinding,
    current_binding: Option<&UiSessionBinding>,
    expected_restore_generation: Option<u64>,
    current_restore_generation: Option<u64>,
) -> bool {
    expected_generation == current_generation
        && focus_allowed_and_unchanged
        && current_binding == Some(expected_binding)
        && expected_restore_generation == current_restore_generation
}

/// CloseTab ACK 只能沿仍未换代的原活动 tab 意图交接，焦点边界由窗口检查结果明确传入。
///
/// @author kongweiguang
fn close_tab_focus_is_current(
    intent: &CloseTabFocusIntent,
    closing_tab_id: &TabId,
    current_navigation_generation: u64,
    current_pane_focus_generation: u64,
    focus_still_owned: bool,
) -> bool {
    intent.tab_id == *closing_tab_id
        && intent.navigation_generation == current_navigation_generation
        && intent.pane_focus_generation == current_pane_focus_generation
        && focus_still_owned
}

/// 搜索关闭票据只允许原查询框、其退役后留下的无焦点态、原 pane 或 Root 继续完成交接。
/// GPUI 在精确 FocusHandle 对应的节点退出渲染树后会把 dispatch path 回退到 App；仅对票据中的原搜索/pane 句柄接受该回退。
/// Modal、其它 Editor 和新代次仍由此所有权门及调用方的导航/焦点代次门拒绝。
///
/// @author kongweiguang
fn close_tab_focus_owner_is_current<T: Eq>(
    current_focus: Option<&T>,
    expected_focus: Option<&T>,
    closing_pane_focus: Option<&T>,
    closing_search_focus: Option<&T>,
    root_focus: &T,
    focus_scope: keybindings::KeybindingFocusScope,
) -> bool {
    if focus_scope == keybindings::KeybindingFocusScope::Modal {
        return false;
    }

    if let Some(search_focus) = closing_search_focus {
        return match current_focus {
            None => true,
            Some(current) if current == search_focus => matches!(
                focus_scope,
                keybindings::KeybindingFocusScope::Editor
                    | keybindings::KeybindingFocusScope::Terminal
                    | keybindings::KeybindingFocusScope::Workspace
                    | keybindings::KeybindingFocusScope::App
            ),
            Some(current) if current == root_focus => matches!(
                focus_scope,
                keybindings::KeybindingFocusScope::App
                    | keybindings::KeybindingFocusScope::Workspace
                    | keybindings::KeybindingFocusScope::Terminal
            ),
            Some(current) if closing_pane_focus == Some(current) => matches!(
                focus_scope,
                keybindings::KeybindingFocusScope::Terminal
                    | keybindings::KeybindingFocusScope::Workspace
            ),
            Some(_) => false,
        };
    }

    current_focus.is_none_or(|current| {
        let is_original_pane_focus = closing_pane_focus == Some(current);
        let focus_scope_is_owned = matches!(
            focus_scope,
            keybindings::KeybindingFocusScope::Terminal
                | keybindings::KeybindingFocusScope::Workspace
        ) || (is_original_pane_focus
            && focus_scope == keybindings::KeybindingFocusScope::App);
        (expected_focus == Some(current) || is_original_pane_focus || root_focus == current)
            && focus_scope_is_owned
    })
}

/// 按同一个绝对截止时间逐个关闭资源，并保留每项独立回执，确保一项失败不会跳过后续 owner。
async fn close_sessions_until<F, Fut>(
    requests: Vec<SessionCloseRequest>,
    deadline: SessionDeadline,
    mut close_one: F,
) -> Vec<(SessionCloseRequest, Result<(), String>)>
where
    F: FnMut(SessionId, SessionDeadline) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut results = Vec::with_capacity(requests.len());
    for request in requests {
        let result = close_one(request.session_id.clone(), deadline).await;
        results.push((request, result));
    }
    results
}

impl RootView {
    /// 只记录待关闭输入 owner 的物理焦点，或该关闭按钮原生键盘 click 证明的精确控件焦点。
    /// 固定 reducer close 后的 focused survivor；未绑定 pane 不自动创建或改绑，ACK 也不得重新择邻。
    ///
    /// @author kongweiguang
    fn capture_close_survivor_focus(
        &mut self,
        operation: &WorkspaceResourceOperation,
        keyboard_close_focus: Option<&FocusHandle>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<CloseSurvivorFocusIntent> {
        let WorkspaceResourceOperation::ClosePane {
            tab_id, pane_id, ..
        } = operation
        else {
            return None;
        };
        self.capture_close_survivor_focus_for_pane(
            tab_id,
            pane_id,
            keyboard_close_focus,
            window,
            cx,
        )
    }

    /// Split 仍占资源槽时没有 Close operation，故以原始 pane 身份捕获同一交接资料；ACK 重放不能调用此入口。
    /// 仅精确的未提交 preview pane 可借用现有候选布局定位幸存者，普通关闭仍只依据已提交布局。
    ///
    /// @author kongweiguang
    fn capture_close_survivor_focus_for_pane(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        keyboard_close_focus: Option<&FocusHandle>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<CloseSurvivorFocusIntent> {
        if !window.is_window_active()
            || window.has_active_prompt()
            || self.host_shutdown_requested
            || self.center_panel != CenterPanel::Terminal
            || self.focused_agent_terminal
            || self.connection_prompt_modal_open
            || self.split_target_picker.read(cx).is_open()
            || logical_input_modal_blocked(
                self.connections_modal_is_active(),
                self.snippet_editor_modal_open,
                self.root_confirmation_owner.is_some(),
                self.pending_quit_intent.is_some() || self.quit_ready_intent.is_some(),
            )
        {
            return None;
        }
        if let Some(close_focus) = keyboard_close_focus {
            if !close_focus.is_focused(window) {
                return None;
            }
        } else {
            let closing_binding = self.logical_focused_pane_binding(cx)?;
            if closing_binding.owner
                != (SessionOwner::Ui {
                    tab_id: tab_id.clone(),
                    pane_id: pane_id.clone(),
                })
                || !self.pane_input_binding_is_focused(&closing_binding, window, cx)
            {
                return None;
            }
        }
        let snapshot = self.workspace_controller.as_ref()?.snapshot();
        if snapshot.active_tab_id.as_ref() != Some(tab_id) {
            return None;
        }
        let committed_layout = snapshot
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)?
            .terminal_layout()?;
        let preview = self.pending_workspace_split_preview(cx);
        let layout = preview
            .as_ref()
            .filter(|(preview, _, _)| {
                preview.tab_id == *tab_id
                    && preview.pane_id == *pane_id
                    && snapshot
                        .focused_pane_id
                        .as_ref()
                        .is_some_and(|focused| committed_layout.contains_pane(focused))
            })
            .map_or(committed_layout, |(_, layout, _)| layout);
        let survivor_pane =
            close_survivor_pane(layout, pane_id, snapshot.focused_pane_id.as_ref()?)?;
        let survivor = self.workspace_runtime.pane(&survivor_pane)?;
        if survivor.phase != RuntimePanePhase::Ready || survivor.tab_id != *tab_id {
            return None;
        }
        let session_id = survivor.session_id.as_ref()?;
        let binding = self.pane_input_handlers.get(session_id)?.binding.clone();
        if binding.session_id != *session_id
            || binding.owner
                != (SessionOwner::Ui {
                    tab_id: tab_id.clone(),
                    pane_id: survivor_pane.clone(),
                })
        {
            return None;
        }
        let expected_focus = window.focused(cx)?;
        self.clear_pending_pane_focus();
        Some(CloseSurvivorFocusIntent {
            focus: PendingPaneFocusIntent {
                generation: self.pane_focus_intent_generation,
                tab_id: tab_id.clone(),
                pane_id: survivor_pane.clone(),
                session_id: Some(binding.session_id.clone()),
                restore_generation: self
                    .workspace_restore_generations
                    .get(&survivor_pane)
                    .copied(),
                expected_focus: Some(expected_focus),
            },
            binding,
        })
    }

    /// 只在原 close 操作成功提交后排窗口交接；用户切焦点、模态或退出准备都优先于晚 ACK。
    /// 完整 binding 与恢复代次仍相同时复用原焦点入口，不直发按键、不绕过关闭或退出门禁。
    ///
    /// @author kongweiguang
    fn complete_close_survivor_focus(
        &mut self,
        handoff: Option<CloseSurvivorFocusIntent>,
        cx: &mut Context<Self>,
    ) {
        let Some(handoff) = handoff else {
            return;
        };
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(window_handle, move |_, window, app| {
                let _ = this.update(app, |root, cx| {
                    let current_binding = root.logical_focused_pane_binding(cx);
                    let focus_allowed_and_unchanged = window.is_window_active()
                        && !window.has_active_prompt()
                        && !root.host_shutdown_requested
                        && root.center_panel == CenterPanel::Terminal
                        && !root.connection_prompt_modal_open
                        && !root.split_target_picker.read(cx).is_open()
                        && root
                            .workspace_controller
                            .as_ref()
                            .is_some_and(|controller| {
                                let snapshot = controller.snapshot();
                                snapshot.active_tab_id.as_ref() == Some(&handoff.focus.tab_id)
                                    && snapshot.focused_pane_id.as_ref()
                                        == Some(&handoff.focus.pane_id)
                            })
                        && !logical_input_modal_blocked(
                            root.connections_modal_is_active(),
                            root.snippet_editor_modal_open,
                            root.root_confirmation_owner.is_some(),
                            root.pending_quit_intent.is_some() || root.quit_ready_intent.is_some(),
                        )
                        && window.focused(cx) == handoff.focus.expected_focus;
                    if close_survivor_focus_is_current(
                        handoff.focus.generation,
                        root.pane_focus_intent_generation,
                        focus_allowed_and_unchanged,
                        &handoff.binding,
                        current_binding.as_ref(),
                        handoff.focus.restore_generation,
                        root.workspace_restore_generations
                            .get(&handoff.focus.pane_id)
                            .copied(),
                    ) {
                        root.request_workspace_pane_focus(
                            handoff.focus.tab_id,
                            handoff.focus.pane_id,
                            window,
                            cx,
                        );
                    }
                });
            });
        })
        .detach();
    }

    /// 仅在原活动 terminal tab 的关闭提交后交接；使用导航代次和原焦点句柄拒绝晚 ACK 抢占新目标。
    /// 有剩余 terminal pane 时保留 reducer 选中的 pane；若下一活动标签是文件/传输标签，复用统一激活入口切换面板。
    /// 工作区确实为空时只把快捷键焦点交还 Root，避免关闭 ACK 抢占稍后产生的其它焦点。
    ///
    /// @author kongweiguang
    fn complete_close_tab_focus(
        &mut self,
        handoff: Option<CloseTabFocusIntent>,
        cx: &mut Context<Self>,
    ) {
        let Some(handoff) = handoff else {
            return;
        };
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            // Dialog callbacks emit Close before GPUI releases the dialog focus scope. Defer once
            // so its normal dismissal can run; if a dialog is still active next frame, refuse the
            // handoff instead of retaining a retry task or taking focus from a newer modal.
            cx.background_executor()
                .timer(Duration::from_millis(16))
                .await;
            let _ = cx.update_window(window_handle, move |_, window, app| {
                if !window.is_window_active() || window.has_active_dialog(app) {
                    return;
                }
                let _ = this.update(app, |root, cx| {
                    let current_focus = window.focused(cx);
                    let root_modal_open = window.has_active_prompt()
                        || root.connection_prompt_modal_open
                        || root.split_target_picker.read(cx).is_open()
                        || root.connections_modal_is_active()
                        || root.snippet_editor_modal_open
                        || root.root_confirmation_owner.is_some()
                        || root.pending_quit_intent.is_some()
                        || root.quit_ready_intent.is_some();
                    let focus_scope = keybinding_focus::classify_focus_scope(
                        &window.context_stack(),
                        root_modal_open,
                    );
                    let focus_still_owned = close_tab_focus_owner_is_current(
                        current_focus.as_ref(),
                        handoff.expected_focus.as_ref(),
                        handoff.closing_pane_focus.as_ref(),
                        handoff.closing_search_focus.as_ref(),
                        &root.focus_handle,
                        focus_scope,
                    );
                    if !window.is_window_active()
                        || root_modal_open
                        || root.host_shutdown_requested
                        || root.center_panel != CenterPanel::Terminal
                        || root.focused_agent_terminal
                        || logical_input_modal_blocked(
                            root.connections_modal_is_active(),
                            root.snippet_editor_modal_open,
                            root.root_confirmation_owner.is_some(),
                            root.pending_quit_intent.is_some() || root.quit_ready_intent.is_some(),
                        )
                        || !close_tab_focus_is_current(
                            &handoff,
                            &handoff.tab_id,
                            root.surface_navigation_generation,
                            root.pane_focus_intent_generation,
                            focus_still_owned,
                        )
                        || root
                            .workspace_controller
                            .as_ref()
                            .is_some_and(|controller| {
                                controller.pending_close_batch_remaining_count().is_some()
                            })
                    {
                        return;
                    }

                    let Some((active_tab_id, next_pane, workspace_is_empty)) =
                        root.workspace_controller.as_ref().map(|controller| {
                            let snapshot = controller.snapshot();
                            let next_pane = snapshot.active_tab_id.as_ref().and_then(|tab_id| {
                                snapshot
                                    .terminal_tabs
                                    .iter()
                                    .find(|tab| tab.id() == tab_id)
                                    .and_then(WorkspaceSessionTab::terminal_layout)
                                    .and_then(|layout| {
                                        snapshot
                                            .focused_pane_id
                                            .as_ref()
                                            .filter(|pane_id| layout.contains_pane(pane_id))
                                            .cloned()
                                            .or_else(|| layout.pane_ids().into_iter().next())
                                    })
                            });
                            (
                                snapshot.active_tab_id.clone(),
                                next_pane,
                                snapshot.active_tab_id.is_none()
                                    && snapshot.terminal_tabs.is_empty(),
                            )
                        })
                    else {
                        return;
                    };
                    if active_tab_id.as_ref() == Some(&handoff.tab_id) {
                        return;
                    }
                    if let Some(tab_id) = active_tab_id {
                        if let Some(pane_id) = next_pane {
                            root.request_workspace_pane_focus(tab_id, pane_id, window, cx);
                        } else {
                            // 非终端活动标签没有 pane；统一入口负责切换 Editor/Files 并加载对应文档或传输视图。
                            root.activate_workspace_tab(&tab_id, window, cx);
                        }
                    } else if workspace_is_empty {
                        root.clear_pending_pane_focus();
                        root.set_reported_focus_session(None, cx);
                        window.focus(&root.focus_handle, cx);
                    }
                });
            });
        })
        .detach();
    }

    /// Root 内的快捷键和最后 pane 关闭路径已持有 Root 可变借用；同步捕获焦点后抑制子视图 hook，
    /// 避免确认请求回调重入 Root，同时保留 UI 菜单路径的同一关闭确认和请求代次语义。
    ///
    /// @author kongweiguang
    pub(super) fn request_workspace_tab_close_with_confirmation(
        &mut self,
        tab_id: TabId,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        if !window.has_active_dialog(cx) {
            self.pending_close_tab_confirmation_focus = None;
            self.pending_close_batch_confirmation_focus = None;
        }
        let focus = self.capture_close_tab_focus_for_tab(&tab_id, window, cx);
        if let Some(request_id) = self.workspace_tabs_view.update(cx, |tabs, tabs_cx| {
            tabs.request_close_tab_from_root_with_prepared_focus(tab_id.clone(), window, tabs_cx)
        }) {
            self.pending_close_tab_confirmation_focus = Some(
                PendingCloseTabConfirmationFocus::new(request_id, tab_id, focus),
            );
        }
    }

    /// 只为确认前仍活动且无真实 Dialog/Prompt 的 terminal tab 保存焦点来源；可变 Window 让真实 toolkit dialog 参与门禁。
    /// 精确属于待关闭 session 的搜索输入可携带自身句柄，ACK 仍须通过导航与焦点代次门禁。
    ///
    /// @author kongweiguang
    fn capture_close_tab_focus(
        &self,
        operation: &WorkspaceResourceOperation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<CloseTabFocusIntent> {
        let WorkspaceResourceOperation::CloseTab { tab_id, tab, .. } = operation else {
            return None;
        };
        if !matches!(tab.as_ref(), WorkspaceSessionTab::Terminal { .. }) {
            return None;
        }
        self.capture_close_tab_focus_for_tab(tab_id, window, cx)
    }

    /// Deferred CloseTab 尚未有 reducer operation 时，仍按同一窗口和当前 active-tab 证据捕获原始焦点代次；可变 Window 用于 dialog 门禁。
    ///
    /// @author kongweiguang
    pub(super) fn capture_close_tab_focus_for_tab(
        &self,
        tab_id: &TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<CloseTabFocusIntent> {
        if !window.is_window_active()
            || window.has_active_dialog(cx)
            || window.has_active_prompt()
            || self.host_shutdown_requested
            || self.center_panel != CenterPanel::Terminal
            || self.focused_agent_terminal
            || self.connection_prompt_modal_open
            || self.split_target_picker.read(cx).is_open()
            || logical_input_modal_blocked(
                self.connections_modal_is_active(),
                self.snippet_editor_modal_open,
                self.root_confirmation_owner.is_some(),
                self.pending_quit_intent.is_some() || self.quit_ready_intent.is_some(),
            )
        {
            return None;
        }
        let focus_scope = keybinding_focus::classify_focus_scope(&window.context_stack(), false);
        let expected_focus = window.focused(cx);
        let snapshot = self.workspace_controller.as_ref()?.snapshot();
        if snapshot.active_tab_id.as_ref() != Some(tab_id) {
            return None;
        }
        let closing_tab = snapshot
            .terminal_tabs
            .iter()
            .find(|candidate| candidate.id() == tab_id)?;
        if !matches!(closing_tab, WorkspaceSessionTab::Terminal { .. }) {
            return None;
        }
        let closing_search_focus = expected_focus.as_ref().and_then(|current_focus| {
            self.focused_terminal_search_focus_for_tab(tab_id, closing_tab, current_focus, cx)
        });
        if matches!(
            focus_scope,
            keybindings::KeybindingFocusScope::Editor | keybindings::KeybindingFocusScope::App
        ) && expected_focus.is_some()
            && closing_search_focus.is_none()
        {
            return None;
        }
        if closing_search_focus.is_some()
            && focus_scope != keybindings::KeybindingFocusScope::Editor
        {
            return None;
        }
        let closing_pane_focus = closing_tab
            .terminal_layout()
            .and_then(|layout| {
                snapshot
                    .focused_pane_id
                    .as_ref()
                    .filter(|pane_id| layout.contains_pane(pane_id))
            })
            .and_then(|pane_id| {
                let pane = self.workspace_runtime.pane(pane_id)?;
                if pane.tab_id != *tab_id {
                    return None;
                }
                let session_id = pane.session_id.as_ref()?;
                let registration = self.pane_input_handlers.get(session_id)?;
                (registration.binding.session_id == *session_id
                    && registration.binding.owner
                        == (SessionOwner::Ui {
                            tab_id: tab_id.clone(),
                            pane_id: pane_id.clone(),
                        }))
                .then(|| registration.entity.read(cx).focus_handle())
            });
        Some(CloseTabFocusIntent {
            tab_id: tab_id.clone(),
            navigation_generation: self.surface_navigation_generation,
            pane_focus_generation: self.pane_focus_intent_generation,
            expected_focus,
            closing_pane_focus,
            closing_search_focus,
        })
    }

    /// 只识别当前聚焦且属于待关闭 tab 的终端搜索框；退出态 binding 由 Root 保留供历史视图使用。
    /// 用查询 Entity 的确切 FocusHandle 做 ACK 比对，避免把其它 Editor 焦点当作关闭意图。
    ///
    /// @author kongweiguang
    fn focused_terminal_search_focus_for_tab(
        &self,
        tab_id: &TabId,
        closing_tab: &WorkspaceSessionTab,
        current_focus: &FocusHandle,
        cx: &Context<Self>,
    ) -> Option<FocusHandle> {
        let layout = closing_tab.terminal_layout()?;
        for pane_id in layout.pane_ids() {
            let Some(pane) = self.workspace_runtime.pane(&pane_id) else {
                continue;
            };
            if pane.tab_id != *tab_id {
                continue;
            }
            let Some(session_id) = pane.session_id.as_ref() else {
                continue;
            };
            let Some(binding) = self.terminal_view_bindings.get(session_id) else {
                continue;
            };
            if binding.session_id != *session_id
                || binding.owner
                    != (SessionOwner::Ui {
                        tab_id: tab_id.clone(),
                        pane_id: pane_id.clone(),
                    })
            {
                continue;
            }
            let Some(tools) = self.workspace_tools.get(session_id) else {
                continue;
            };
            let Some(search) = tools.read(cx).search_overlay() else {
                continue;
            };
            let search_focus = search.read(cx).query_focus_handle(cx);
            if &search_focus == current_focus {
                return Some(search_focus);
            }
        }
        None
    }

    /// 有真实窗口的用户关闭才可携带焦点意图；可变 Window 供真实 dialog 门禁使用，后台 ACK 不重捕获。
    /// 后台 ACK 重入不凭当前选择重新捕获用户意图，仍走无焦点参数的资源入口。
    ///
    /// @author kongweiguang
    pub(super) fn handle_workspace_resource_operation_from_window(
        &mut self,
        operation: WorkspaceResourceOperation,
        keyboard_close_focus: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.handle_workspace_resource_operation_from_window_with_tab_focus(
            operation,
            keyboard_close_focus,
            None,
            window,
            cx,
        );
    }

    /// 已确认弹层传入 `Some(ticket)` 时使用弹层前快照；可变 Window 供 dialog 门禁使用，`Some(None)` 禁止迟到补捕获。
    ///
    /// @author kongweiguang
    pub(super) fn handle_workspace_resource_operation_from_window_with_tab_focus(
        &mut self,
        operation: WorkspaceResourceOperation,
        keyboard_close_focus: Option<FocusHandle>,
        tab_close_focus: Option<Option<CloseTabFocusIntent>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let handoff = self.capture_close_survivor_focus(
            &operation,
            keyboard_close_focus.as_ref(),
            window,
            cx,
        );
        let tab_handoff =
            tab_close_focus.unwrap_or_else(|| self.capture_close_tab_focus(&operation, window, cx));
        self.handle_workspace_resource_operation_with_focus(operation, handoff, tab_handoff, cx);
    }

    /// 捕获/确认/取消都用稳定 TabId 和请求代次相关联；可变 Window 检查真实 dialog，Requested 在弹层打开前同步运行。
    ///
    /// @author kongweiguang
    pub(super) fn handle_workspace_tab_close_confirmation_focus(
        &mut self,
        phase: WorkspaceTabCloseConfirmationFocusPhase,
        target: WorkspaceTabCloseConfirmationFocusTarget,
        request_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match phase {
            WorkspaceTabCloseConfirmationFocusPhase::Requested => match target {
                WorkspaceTabCloseConfirmationFocusTarget::Tab(tab_id) => {
                    let focus = self.capture_close_tab_focus_for_tab(&tab_id, window, cx);
                    self.pending_close_tab_confirmation_focus = Some(
                        PendingCloseTabConfirmationFocus::new(request_id, tab_id, focus),
                    );
                }
                WorkspaceTabCloseConfirmationFocusTarget::Batch(intent) => {
                    let (target_tab_id, focus) =
                        self.capture_close_batch_focus_for_intent(&intent, window, cx);
                    self.pending_close_batch_confirmation_focus =
                        Some(PendingCloseBatchConfirmationFocus::new(
                            request_id,
                            intent,
                            target_tab_id,
                            focus,
                        ));
                }
            },
            WorkspaceTabCloseConfirmationFocusPhase::Confirmed => match target {
                WorkspaceTabCloseConfirmationFocusTarget::Tab(tab_id) => {
                    if let Some(pending) = self.pending_close_tab_confirmation_focus.as_mut() {
                        let _ = pending.confirm(request_id, &tab_id);
                    }
                }
                WorkspaceTabCloseConfirmationFocusTarget::Batch(intent) => {
                    if let Some(pending) = self.pending_close_batch_confirmation_focus.as_mut() {
                        let _ = pending.confirm(request_id, &intent);
                    }
                }
            },
            WorkspaceTabCloseConfirmationFocusPhase::Cancelled => match target {
                WorkspaceTabCloseConfirmationFocusTarget::Tab(tab_id) => {
                    if self
                        .pending_close_tab_confirmation_focus
                        .as_ref()
                        .is_some_and(|pending| pending.cancel(request_id, &tab_id))
                    {
                        self.pending_close_tab_confirmation_focus = None;
                    }
                }
                WorkspaceTabCloseConfirmationFocusTarget::Batch(intent) => {
                    if self
                        .pending_close_batch_confirmation_focus
                        .as_ref()
                        .is_some_and(|pending| pending.cancel(request_id, &intent))
                    {
                        self.pending_close_batch_confirmation_focus = None;
                    }
                }
            },
        }
    }

    /// 批次只捕获仍活动且处于固定目标快照中的 terminal tab；可变 Window 用于真实 dialog 门禁。
    ///
    /// @author kongweiguang
    fn capture_close_batch_focus_for_intent(
        &self,
        intent: &WorkspaceCloseBatchIntent,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) -> (Option<TabId>, Option<CloseTabFocusIntent>) {
        let Some(snapshot) = self
            .workspace_controller
            .as_ref()
            .map(WorkspaceController::snapshot)
        else {
            return (None, None);
        };
        let Some(target_tab_id) = snapshot
            .active_tab_id
            .as_ref()
            .filter(|tab_id| intent.tab_ids().contains(tab_id))
            .filter(|tab_id| {
                snapshot.terminal_tabs.iter().any(|tab| {
                    tab.id() == *tab_id && matches!(tab, WorkspaceSessionTab::Terminal { .. })
                })
            })
            .cloned()
        else {
            return (None, None);
        };
        let focus = self.capture_close_tab_focus_for_tab(&target_tab_id, window, cx);
        (Some(target_tab_id), focus)
    }

    /// Confirmed Close consumes only its own pre-modal ticket; mismatch leaves newer requests untouched.
    ///
    /// @author kongweiguang
    fn take_confirmed_close_tab_confirmation_focus(
        &mut self,
        tab_id: &TabId,
    ) -> Option<Option<CloseTabFocusIntent>> {
        let pending = self.pending_close_tab_confirmation_focus.as_mut()?;
        let request_id = pending.request_id;
        let focus = pending.take_confirmed(request_id, tab_id)?;
        self.pending_close_tab_confirmation_focus = None;
        Some(focus)
    }

    /// CloseBatch 仅消费与原始固定目标集匹配的一次确认，不让迟到弹层读取当前活动标签。
    ///
    /// @author kongweiguang
    fn take_confirmed_close_batch_confirmation_focus(
        &mut self,
        intent: &WorkspaceCloseBatchIntent,
    ) -> Option<(Option<TabId>, Option<CloseTabFocusIntent>)> {
        let pending = self.pending_close_batch_confirmation_focus.as_mut()?;
        let request_id = pending.request_id;
        let focus = pending.take_confirmed(request_id, intent)?;
        self.pending_close_batch_confirmation_focus = None;
        Some(focus)
    }

    /// begin close 后撤销 live 输入；只保留自然退出时冻结的 exact view binding，供失败 ACK 恢复只读历史。
    /// 不向即将退役的会话补发 blur，也不释放 session cleanup owner。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_workspace_session_input_for_close(
        &mut self,
        session_id: &SessionId,
        cx: &mut Context<RootView>,
    ) -> QueueDropSummary {
        if self.reported_focus_session.as_ref() == Some(session_id) {
            self.reported_focus_session = None;
        }
        let retired_history_binding = self
            .workspace_runtime
            .pane_for_session(session_id)
            .and_then(|pane_id| {
                self.terminal_view_bindings
                    .get(session_id)
                    .filter(|binding| {
                        self.workspace_runtime
                            .retired_history_binding_matches(pane_id, binding)
                    })
                    .cloned()
            });
        self.invalidate_pane_input_handler(session_id, cx);
        if let Some(binding) = retired_history_binding {
            // Preserve only the exact naturally retired view ticket; runtime phase gates it until close ACK.
            self.terminal_view_bindings
                .insert(session_id.clone(), binding);
        }
        self.session_commands.cancel_pending(session_id)
    }

    /// 批量关闭先检查全部目标，避免已受理中的一个面板被部分关闭丢失回执。
    ///
    /// @author kongweiguang
    fn prepare_transfer_panes_for_close(
        &mut self,
        tab_ids: &[TabId],
        cx: &mut Context<RootView>,
    ) -> bool {
        let panes = tab_ids
            .iter()
            .flat_map(|tab_id| {
                let mut panes = if *tab_id == self.sftp_workbench_tab_id {
                    self.sftp_workbench_tab_open
                        .then(|| self.files_pane.clone())
                        .flatten()
                        .into_iter()
                        .collect::<Vec<_>>()
                } else {
                    self.workspace_files
                        .files_pane(tab_id)
                        .into_iter()
                        .collect::<Vec<_>>()
                };
                panes.extend(self.workspace_files.host_directory_panes(tab_id));
                panes
            })
            .collect::<Vec<_>>();
        if panes
            .iter()
            .any(|pane| pane.read(cx).file_workspace_directory_close_blocked())
        {
            self.status = Some(crate::locale::text(
                "传输任务正在加入队列，请等待受理结果后再关闭。",
                "Transfer tasks are being queued. Wait for the result before closing.",
            ));
            cx.notify();
            return false;
        }
        for pane in panes {
            pane.update(cx, |pane, cx| pane.cancel_transfer_preparation(cx));
        }
        true
    }

    /// 仅在工作区批量关闭时预检全部持久传输来源；普通退出路径不经过此入口。
    ///
    /// @author kongweiguang
    fn defer_transfer_close_until_clear(
        &mut self,
        event: &WorkspaceTabEvent,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) -> bool {
        if self.host_shutdown_requested || !matches!(event, WorkspaceTabEvent::CloseBatch(_)) {
            return false;
        }
        let tabs = self
            .workspace_controller
            .as_ref()
            .map(|controller| controller.snapshot().terminal_tabs.clone())
            .unwrap_or_default();
        let targets = transfer_close_targets_for_event(event, &tabs, &self.sftp_workbench_tab_id);
        self.begin_transfer_close_guard(
            PendingTransferCloseAction::WorkspaceEvent(event.clone()),
            targets,
            Some(window),
            cx,
        )
    }

    /// ClosePane/CloseTab 复用同一来源票据；只在异步持有时盒装焦点意图，回投仍使用原所有权。
    ///
    /// @author kongweiguang
    fn defer_transfer_resource_operation(
        &mut self,
        operation: WorkspaceResourceOperation,
        close_focus: Option<CloseSurvivorFocusIntent>,
        close_tab_focus: Option<CloseTabFocusIntent>,
        cx: &mut Context<RootView>,
    ) -> bool {
        if self.host_shutdown_requested {
            return false;
        }
        let tabs = self
            .workspace_controller
            .as_ref()
            .map(|controller| controller.snapshot().terminal_tabs.clone())
            .unwrap_or_default();
        let targets = transfer_close_targets_for_operation(&operation, &tabs);
        self.begin_transfer_close_guard(
            PendingTransferCloseAction::ResourceOperation {
                operation,
                close_focus: close_focus.map(Box::new),
                close_tab_focus,
            },
            targets,
            None,
            cx,
        )
    }

    /// 同一单槽门禁覆盖窗口事件和直接资源操作；服务缺失时沿原流程关闭，已装配服务的查询错误则失败关闭。
    ///
    /// @author kongweiguang
    fn begin_transfer_close_guard(
        &mut self,
        action: PendingTransferCloseAction,
        targets: Vec<TransferCloseTarget>,
        window: Option<&mut Window>,
        cx: &mut Context<RootView>,
    ) -> bool {
        let transfers = self.services.transfers.clone();
        if !should_start_transfer_close_guard(
            self.host_shutdown_requested,
            transfers.is_some(),
            targets.len(),
        ) {
            return false;
        }
        if self.pending_transfer_close_guard.is_some() {
            let message = crate::locale::text(
                "正在核对传输状态，请稍后重试关闭。",
                "Transfer status is being checked. Try closing again shortly.",
            );
            self.reject_transfer_blocked_resource_operation(&action, message, cx);
            return true;
        }
        if !self.prepare_transfer_close_targets(&targets, cx) {
            if let PendingTransferCloseAction::ResourceOperation { operation, .. } = &action {
                self.complete_workspace_resource_failure(
                    operation.operation_id(),
                    crate::locale::text(
                        "传输任务正在加入队列，关闭未执行。",
                        "A transfer is still being queued; the close was not run.",
                    ),
                    cx,
                );
            }
            return true;
        }
        let Some(transfers) = transfers else {
            return false;
        };

        self.transfer_close_guard_generation = self.transfer_close_guard_generation.wrapping_add(1);
        let generation = self.transfer_close_guard_generation;
        let ticket = PendingTransferCloseGuard::new(generation, action, targets);
        let query_targets = ticket.targets.clone();
        self.pending_transfer_close_guard = Some(ticket);
        let executor = self.services.executor.clone();
        let query = async move {
            executor
                .run(move |cancellation| async move {
                    query_transfer_close_blockers(&transfers, &query_targets, &cancellation).await
                })
                .await
        };
        if let Some(window) = window {
            cx.spawn_in(window, async move |this, cx| {
                let result = query.await;
                let _ = this.update_in(cx, |root, window, cx| {
                    root.finish_transfer_close_guard(generation, result, Some(window), cx);
                });
            })
            .detach();
        } else {
            cx.spawn(async move |this, cx| {
                let result = query.await;
                let _ = this.update(cx, |root, cx| {
                    root.finish_transfer_close_guard(generation, result, None, cx);
                });
            })
            .detach();
        }
        true
    }

    /// 受理屏障按冻结批次来源核对，面板切换不使在途提交失去门禁；仅取消当前匹配来源的未提交准备。
    ///
    /// @author kongweiguang
    fn prepare_transfer_close_targets(
        &mut self,
        targets: &[TransferCloseTarget],
        cx: &mut Context<RootView>,
    ) -> bool {
        let mut panes = Vec::new();
        for target in targets {
            let pane = match &target.origin {
                TransferOrigin::TerminalPane(_) | TransferOrigin::WorkspaceFile(_) => self
                    .sftp_panel
                    .clone()
                    .filter(|pane| pane.read(cx).transfer_origin_matches(&target.origin)),
                TransferOrigin::SftpWorkspace(tab_id) => self.workspace_files.files_pane(tab_id),
                TransferOrigin::SharedWorkbench => None,
            };
            if let Some(pane) = pane
                && !panes.iter().any(
                    |existing: &gpui_kit::Entity<crate::features::files::FilesPane>| {
                        existing.entity_id() == pane.entity_id()
                    },
                )
            {
                panes.push(pane);
            }
        }
        let compact_enqueue_pending = self.sftp_panel.as_ref().is_some_and(|pane| {
            targets.iter().any(|target| {
                pane.read(cx)
                    .transfer_enqueue_in_progress_for_origin(&target.origin)
            })
        });
        if compact_enqueue_pending
            || panes
                .iter()
                .any(|pane| pane.read(cx).file_workspace_directory_close_blocked())
        {
            self.status = Some(crate::locale::text(
                "传输任务正在加入队列，请等待受理结果后再关闭。",
                "Transfer tasks are being queued. Wait for the result before closing.",
            ));
            cx.notify();
            return false;
        }
        for pane in panes {
            pane.update(cx, |pane, cx| pane.cancel_transfer_preparation(cx));
        }
        true
    }

    /// 异步结果先验证请求代次和完整目标 descriptor；回投前解包原焦点票据，不重建当前选择意图。
    ///
    /// @author kongweiguang
    fn finish_transfer_close_guard(
        &mut self,
        generation: u64,
        result: kerminal_application::AppResult<Vec<TransferCloseTarget>>,
        window: Option<&mut Window>,
        cx: &mut Context<RootView>,
    ) {
        let Some(current_ticket) = self.pending_transfer_close_guard.as_ref() else {
            return;
        };
        if current_ticket.generation != generation {
            return;
        }
        let Some(ticket) = self.pending_transfer_close_guard.take() else {
            return;
        };
        if self.host_shutdown_requested {
            return;
        }
        let current_tabs = self
            .workspace_controller
            .as_ref()
            .map(|controller| controller.snapshot().terminal_tabs.clone())
            .unwrap_or_default();
        if !ticket.is_current(generation, &current_tabs) {
            if let PendingTransferCloseAction::ResourceOperation { operation, .. } = &ticket.action
            {
                self.complete_workspace_resource_failure(
                    operation.operation_id(),
                    crate::locale::text(
                        "关闭目标已变化，原资源操作未执行。",
                        "The close target changed; the original resource operation was not run.",
                    ),
                    cx,
                );
            }
            return;
        }
        if !self.prepare_transfer_close_targets(&ticket.targets, cx) {
            if let PendingTransferCloseAction::ResourceOperation { operation, .. } = &ticket.action
            {
                self.complete_workspace_resource_failure(
                    operation.operation_id(),
                    crate::locale::text(
                        "传输任务正在加入队列，关闭未执行。",
                        "A transfer is still being queued; the close was not run.",
                    ),
                    cx,
                );
            }
            return;
        }
        match transfer_close_guard_decision(result) {
            TransferCloseGuardDecision::Allow => match ticket.action {
                PendingTransferCloseAction::WorkspaceEvent(event) => {
                    if let Some(window) = window {
                        self.apply_workspace_tab_event(&event, window, cx);
                    }
                }
                PendingTransferCloseAction::ResourceOperation {
                    operation,
                    close_focus,
                    close_tab_focus,
                } => self.apply_workspace_resource_operation_with_focus(
                    operation,
                    close_focus.map(|intent| *intent),
                    close_tab_focus,
                    cx,
                ),
            },
            TransferCloseGuardDecision::Blocked(blockers) => {
                if let Some(window) = window {
                    self.reveal_transfer_close_sources(&blockers, Some(window), cx);
                } else {
                    self.reveal_transfer_close_sources(&blockers, None, cx);
                }
                let message = crate::locale::text(
                    "传输仍有待处理工作，标签保持打开；请先处理传输队列。",
                    "Transfers still need attention. The tab remains open; review the transfer queue first.",
                );
                self.reject_transfer_blocked_resource_operation(&ticket.action, message, cx);
            }
            TransferCloseGuardDecision::QueryFailed(error) => {
                if let Some(window) = window {
                    self.reveal_transfer_close_sources(&ticket.targets, Some(window), cx);
                } else {
                    self.reveal_transfer_close_sources(&ticket.targets, None, cx);
                }
                let message = crate::locale::text(
                    format!("传输状态核对失败，标签保持打开：{}", error.public_message()),
                    format!(
                        "Transfer status check failed; the tab remains open: {}",
                        error.public_message()
                    ),
                );
                self.reject_transfer_blocked_resource_operation(&ticket.action, message, cx);
            }
        }
    }

    /// 资源入口没有 Window 时仍刷新精确来源队列；窗口事件另外激活对应工作区与 SFTP 工具。
    ///
    /// @author kongweiguang
    fn reveal_transfer_close_sources(
        &mut self,
        targets: &[TransferCloseTarget],
        window: Option<&mut Window>,
        cx: &mut Context<RootView>,
    ) {
        if let (Some(first), Some(window)) = (targets.first(), window) {
            match (&first.origin, &first.descriptor) {
                (
                    TransferOrigin::TerminalPane(_),
                    TransferCloseDescriptor::Pane { tab, pane_id },
                ) => {
                    self.activate_workspace_tab_surface(tab.id(), true, window, cx);
                    self.focus_workspace_pane(tab.id().clone(), pane_id.clone(), window, cx);
                    self.reveal_sftp_tool_if_needed(window, cx);
                    self.try_bind_files_from_active_terminal(cx);
                }
                (_, TransferCloseDescriptor::Tab(tab)) => {
                    self.activate_workspace_tab_surface(tab.id(), true, window, cx);
                    if matches!(
                        tab,
                        WorkspaceSessionTab::WorkspaceFile { .. }
                            | WorkspaceSessionTab::FileWorkspace { .. }
                    ) {
                        self.reveal_sftp_tool_if_needed(window, cx);
                        self.try_bind_files_from_active_terminal(cx);
                    }
                }
                _ => {}
            }
        }
        for target in targets {
            match &target.origin {
                TransferOrigin::SftpWorkspace(tab_id) => {
                    if let Some(pane) = self.workspace_files.files_pane(tab_id) {
                        pane.update(cx, |pane, cx| pane.reveal_transfer_queue(cx));
                    }
                }
                TransferOrigin::TerminalPane(_) | TransferOrigin::WorkspaceFile(_) => {
                    if let Some(pane) = self.sftp_panel.clone()
                        && pane.read(cx).transfer_origin_matches(&target.origin)
                    {
                        pane.update(cx, |pane, cx| pane.reveal_transfer_queue(cx));
                    }
                }
                TransferOrigin::SharedWorkbench => {}
            }
        }
    }

    /// 用户看到的既有 SFTP 工具已打开时不调用 toggle，防止阻塞反馈反而隐藏队列。
    ///
    /// @author kongweiguang
    fn reveal_sftp_tool_if_needed(&mut self, window: &mut Window, cx: &mut Context<RootView>) {
        let tool = kerminal_application::preferences::ToolRailToolId::Sftp;
        if self.tool_rail_state.attached_tool() != Some(tool) {
            self.activate_tool_rail_panel_from_shortcut(tool, window, cx);
        }
    }

    /// 资源操作已经由 controller 占有时，阻塞回执必须释放为可重试失败，不能悬置 pending owner。
    ///
    /// @author kongweiguang
    fn reject_transfer_blocked_resource_operation(
        &mut self,
        action: &PendingTransferCloseAction,
        message: SharedString,
        cx: &mut Context<RootView>,
    ) {
        if let PendingTransferCloseAction::ResourceOperation { operation, .. } = action {
            self.complete_workspace_resource_failure(operation.operation_id(), message, cx);
        } else {
            self.status = Some(message);
            cx.notify();
        }
    }

    /// Root 单独接管共享工作台临时 Tab，持久标签与资源 ACK 仍由 controller 更新和关闭。
    /// 返回值只表示 Activate 已接受：持久标签须获 reducer 的 Changed/Unchanged，临时工作台须仍有效；其它路径一律拒绝 Root 导航。
    /// CloseTab 只在窗口入口捕获原活动 tab 的焦点代次，后台 ACK 不按届时的 active tab 重建意图。
    ///
    /// @author kongweiguang
    pub(super) fn handle_workspace_tab_event(
        &mut self,
        event: &WorkspaceTabEvent,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) -> bool {
        if self.window_transfer_preparing.is_some() || self.pending_window_transfer.is_some() {
            self.status = Some("正在转移终端标签，请稍候。".into());
            cx.notify();
            return false;
        }
        if let WorkspaceTabEvent::TransferWindow(tab_id) = event {
            self.request_window_transfer(tab_id.clone(), cx);
            return false;
        }
        if self.defer_transfer_close_until_clear(event, window, cx) {
            return false;
        }
        // 已结束失败且无真实资源的候选不应阻塞其它标签的关闭或结构操作；
        // 激活仍保留失败项可见，由用户显式选择是否丢弃。
        if !matches!(event, WorkspaceTabEvent::Activate(_)) {
            self.discard_unresourced_failed_split_candidate(cx);
        }
        self.apply_workspace_tab_event(event, window, cx)
    }

    /// 关闭来源门禁回执确认无待办后直接应用冻结事件，避免再次触发异步预检。
    ///
    /// @author kongweiguang
    fn apply_workspace_tab_event(
        &mut self,
        event: &WorkspaceTabEvent,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) -> bool {
        let closing_tab_ids = match event {
            WorkspaceTabEvent::Close(tab_id) => vec![tab_id.clone()],
            WorkspaceTabEvent::CloseBatch(intent) => intent.tab_ids().to_vec(),
            _ => Vec::new(),
        };
        if !self.prepare_transfer_panes_for_close(&closing_tab_ids, cx) {
            return false;
        }
        let confirmed_batch_focus = match event {
            WorkspaceTabEvent::CloseBatch(intent) => {
                self.take_confirmed_close_batch_confirmation_focus(intent)
            }
            _ => None,
        };
        let batch_was_pending_at_event_start = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_close_batch_remaining_count())
            .is_some();
        let workbench_tab_id = self.sftp_workbench_tab_id.clone();
        let preferences_tab_id = self.preferences_tab_id.clone();
        let targets_workbench = workspace_tab_event_targets(event, &workbench_tab_id);
        let targets_preferences = workspace_tab_event_targets(event, &preferences_tab_id);
        if targets_workbench && !self.sftp_workbench_tab_open {
            self.status = Some(crate::locale::text(
                "SFTP 工作台标签已关闭，此操作已忽略。",
                "The SFTP workbench tab is closed; this action was ignored.",
            ));
            cx.notify();
            return false;
        }
        if targets_preferences && !self.preferences_tab_open {
            self.status = Some(crate::locale::text(
                "设置标签已关闭，此操作已忽略。",
                "The Settings tab is closed; this action was ignored.",
            ));
            cx.notify();
            return false;
        }
        if targets_workbench && !matches!(event, WorkspaceTabEvent::CloseBatch(_)) {
            match event {
                WorkspaceTabEvent::Activate(_) => {
                    return self.open_shared_sftp_workbench(window, cx);
                }
                WorkspaceTabEvent::Close(_) => {
                    self.close_shared_sftp_workbench(window, cx);
                    self.maybe_close_empty_secondary(cx);
                    return false;
                }
                _ => {
                    self.status = Some(crate::locale::text(
                        "SFTP 工作台只支持激活或关闭，不能重命名、分组或拖动。",
                        "The SFTP workbench can only be activated or closed; it cannot be renamed, grouped, or dragged.",
                    ));
                    cx.notify();
                    return false;
                }
            }
        }
        if targets_preferences && !matches!(event, WorkspaceTabEvent::CloseBatch(_)) {
            match event {
                WorkspaceTabEvent::Activate(_) => {
                    self.open_preferences_tab(window, cx);
                    return self.preferences_tab_is_selected();
                }
                WorkspaceTabEvent::Close(_) => {
                    self.request_close_preferences_tab(window, cx);
                    return false;
                }
                _ => {
                    self.status = Some(crate::locale::text(
                        "设置标签只支持激活或关闭，不能重命名、分组或拖动。",
                        "The Settings tab can only be activated or closed; it cannot be renamed, grouped, or dragged.",
                    ));
                    cx.notify();
                    return false;
                }
            }
        }
        if let WorkspaceTabEvent::FileAction { tab_id, action } = event {
            self.handle_workspace_file_tab_action(tab_id, *action, window, cx);
            return false;
        }
        let mut effective_event = event.clone();
        let mut close_workbench_after_batch = false;
        let mut close_preferences_after_batch = false;
        let mut close_after_batch_targets = None;
        if let WorkspaceTabEvent::CloseBatch(intent) = event
            && (targets_workbench || targets_preferences)
        {
            let mut transient_ids = Vec::with_capacity(2);
            if self.sftp_workbench_tab_open {
                transient_ids.push(&workbench_tab_id);
            }
            if self.preferences_tab_open {
                transient_ids.push(&preferences_tab_id);
            }
            let Some((removed_transient_ids, filtered_intent)) =
                partition_transient_tabs_close_batch(intent, &transient_ids)
            else {
                self.status = Some(crate::locale::text(
                    "临时标签不能作为批量关闭的保留锚点或分组成员。",
                    "Transient tabs cannot be a batch-close anchor or group member.",
                ));
                cx.notify();
                return false;
            };
            close_workbench_after_batch = removed_transient_ids.contains(&workbench_tab_id);
            close_preferences_after_batch = removed_transient_ids.contains(&preferences_tab_id);
            if filtered_intent.tab_ids().is_empty() {
                if close_workbench_after_batch {
                    self.close_shared_sftp_workbench(window, cx);
                    self.maybe_close_empty_secondary(cx);
                }
                if close_preferences_after_batch {
                    self.request_close_preferences_tab(window, cx);
                }
                return false;
            }
            close_after_batch_targets = Some(filtered_intent.tab_ids().to_vec());
            effective_event = WorkspaceTabEvent::CloseBatch(filtered_intent);
        } else if matches!(event, WorkspaceTabEvent::CloseBatch(_)) {
            self.sftp_workbench_close_after_batch = None;
            self.preferences_close_after_batch = None;
        }
        let mut close_batch_focus_override = match (&effective_event, confirmed_batch_focus) {
            (WorkspaceTabEvent::CloseBatch(intent), Some((target_tab_id, focus))) => Some(
                PendingCloseBatchFocus::new(intent.clone(), target_tab_id, focus),
            ),
            _ => None,
        };
        let tab_close_focus_override = match &effective_event {
            WorkspaceTabEvent::Close(tab_id) => {
                self.take_confirmed_close_tab_confirmation_focus(tab_id)
            }
            _ => None,
        };
        let deferred_intent = match event {
            WorkspaceTabEvent::Close(tab_id) => Some(WorkspaceDeferredCloseIntent::Tab {
                tab_id: tab_id.clone(),
            }),
            WorkspaceTabEvent::CloseBatch(intent) => {
                Some(WorkspaceDeferredCloseIntent::Batch(intent.clone()))
            }
            _ => None,
        };
        if let Some(intent) = deferred_intent
            && self.defer_workspace_split_close_intent(
                intent,
                true,
                None,
                tab_close_focus_override.clone(),
                window,
                cx,
            )
        {
            if let Some(ticket) = close_batch_focus_override.take() {
                self.retain_close_batch_focus(ticket, !batch_was_pending_at_event_start);
            }
            return false;
        }
        if close_workbench_after_batch {
            self.pending_sftp_navigation = None;
            self.cancel_plugin_host_open();
            self.surface_navigation_generation = self.surface_navigation_generation.wrapping_add(1);
        }
        if let WorkspaceTabEvent::CloseBatch(intent) = &effective_event {
            let retry = self
                .workspace_controller
                .as_ref()
                .and_then(|controller| controller.retry_pending_close_batch(intent));
            if let Some(operation) = retry {
                if close_workbench_after_batch {
                    self.sftp_workbench_close_after_batch = close_after_batch_targets.clone();
                }
                if close_preferences_after_batch {
                    self.preferences_close_after_batch = close_after_batch_targets.clone();
                }
                // 批次重试同样立即进入等待回执态，Retry/Keep 不能对在途关闭继续显示。
                if let Some(controller) = self.workspace_controller.as_mut() {
                    controller.mark_resource_operation_retrying(operation.operation_id());
                }
                self.handle_workspace_resource_operation(operation, cx);
                return false;
            }
        }
        if let WorkspaceTabEvent::Close(tab_id) = &effective_event {
            let retry = self
                .workspace_controller
                .as_ref()
                .and_then(|controller| controller.retry_pending_resource_operation())
                .filter(|operation| match operation {
                    WorkspaceResourceOperation::CloseTab {
                        tab_id: pending_tab,
                        ..
                    }
                    | WorkspaceResourceOperation::ClosePane {
                        tab_id: pending_tab,
                        ..
                    } => pending_tab == tab_id,
                    WorkspaceResourceOperation::CreatePane { .. } => false,
                });
            if let Some(operation) = retry {
                // 失败 ClosePane 只重试该 pane；标签级关闭必须先保存 Tab 意图，
                // 成功后由既有 replay 关闭余下 pane 并移除标签。
                if matches!(operation, WorkspaceResourceOperation::ClosePane { .. })
                    && !self.retain_failed_close_tab_intent(
                        &operation,
                        tab_close_focus_override.clone().flatten(),
                    )
                {
                    self.status = Some(crate::locale::text(
                        "该分屏已有其它关闭意图，未改写原目标；请先完成或保留该关闭。",
                        "This pane already has another close intent; the original target was not replaced. Finish or keep that close first.",
                    ));
                    cx.notify();
                    return false;
                }
                // 标签关闭重试派发后立即清失败标记，等待态不再暴露 Retry/Keep。
                if let Some(controller) = self.workspace_controller.as_mut() {
                    controller.mark_resource_operation_retrying(operation.operation_id());
                }
                self.handle_workspace_resource_operation_from_window_with_tab_focus(
                    operation,
                    None,
                    tab_close_focus_override.clone(),
                    window,
                    cx,
                );
                return false;
            }
        }
        let refresh_commands_presentation =
            matches!(&effective_event, WorkspaceTabEvent::RenameTab { .. });
        let capture_tab_close_focus = matches!(&effective_event, WorkspaceTabEvent::Close(_));
        let result = self
            .workspace_controller
            .as_mut()
            .map(|controller| controller.apply_tab_event(effective_event));
        let activation_accepted = workspace_tab_activation_accepted(event, result.as_ref());
        if activation_accepted {
            // 只有持久标签切换已提交后，才撤销旧关闭批次留下的临时视图意图。
            self.sftp_workbench_close_after_batch = None;
            self.preferences_close_after_batch = None;
        }
        match result {
            Some(Ok(WorkspaceControllerEffect::Unchanged)) => {}
            Some(Ok(WorkspaceControllerEffect::Changed { .. })) => {
                self.refresh_workspace_views(cx);
                if refresh_commands_presentation {
                    self.refresh_commands_target_presentation(cx);
                }
                self.persist_workspace_snapshot(cx);
            }
            Some(Ok(WorkspaceControllerEffect::ResourceOperation(operation))) => {
                if close_workbench_after_batch {
                    self.sftp_workbench_close_after_batch = close_after_batch_targets.clone();
                }
                if close_preferences_after_batch {
                    self.preferences_close_after_batch = close_after_batch_targets;
                }
                if let Some(ticket) = close_batch_focus_override.take() {
                    self.retain_close_batch_focus(ticket, !batch_was_pending_at_event_start);
                }
                if capture_tab_close_focus {
                    self.handle_workspace_resource_operation_from_window_with_tab_focus(
                        operation,
                        None,
                        tab_close_focus_override,
                        window,
                        cx,
                    );
                } else {
                    self.handle_workspace_resource_operation(operation, cx);
                }
            }
            Some(Err(error)) => {
                self.status = Some(error.public_message().to_owned().into());
                cx.notify();
            }
            None => {
                self.status = Some(crate::locale::text(
                    "工作区尚未就绪，无法更改标签。",
                    "The workspace is not ready to change tabs.",
                ));
                cx.notify();
            }
        }
        activation_accepted
    }

    /// 关闭只移除共享工作台视图并推进导航代次；当前传输仍由 FilesPane 持有，不触碰运行任务。
    ///
    /// @author kongweiguang
    pub(super) fn close_shared_sftp_workbench(
        &mut self,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        if !self.sftp_workbench_tab_open {
            return;
        }
        let workbench_tab_id = self.sftp_workbench_tab_id.clone();
        if !self.prepare_transfer_panes_for_close(std::slice::from_ref(&workbench_tab_id), cx) {
            return;
        }
        let was_selected = self.shared_sftp_workbench_is_selected();
        self.sftp_workbench_tab_open = false;
        self.sftp_workbench_close_after_batch = None;
        self.pending_sftp_navigation = None;
        self.cancel_plugin_host_open();
        self.surface_navigation_generation = self.surface_navigation_generation.wrapping_add(1);
        if was_selected {
            let fallback_tab_id = self.workspace_controller.as_ref().and_then(|controller| {
                let snapshot = controller.snapshot();
                let active_tab_id = snapshot.active_tab_id.as_ref()?;
                snapshot
                    .terminal_tabs
                    .iter()
                    .any(|tab| tab.id() == active_tab_id)
                    .then(|| active_tab_id.clone())
            });
            if let Some(tab_id) = fallback_tab_id {
                self.activate_workspace_tab(&tab_id, window, cx);
            } else {
                self.set_center_panel(CenterPanel::Terminal, window, cx);
            }
        }
        self.refresh_workspace_views(cx);
        cx.notify();
    }

    /// 批量关闭的临时标签延后至全部持久目标提交成功，避免失败回执顺带丢掉当前工作台。
    ///
    /// @author kongweiguang
    fn close_shared_sftp_workbench_after_successful_batch(&mut self, cx: &mut Context<RootView>) {
        let Some(targets) = self.sftp_workbench_close_after_batch.as_ref() else {
            return;
        };
        let Some(controller) = self.workspace_controller.as_ref() else {
            return;
        };
        let snapshot = controller.snapshot();
        let targets_remain = targets
            .iter()
            .any(|target| snapshot.terminal_tabs.iter().any(|tab| tab.id() == target));
        if controller.pending_close_batch_remaining_count().is_some() || targets_remain {
            return;
        }
        self.sftp_workbench_close_after_batch = None;
        if !self.sftp_workbench_tab_open {
            return;
        }
        let workbench_tab_id = self.sftp_workbench_tab_id.clone();
        self.workspace_tabs_view.update(cx, |_, cx| {
            cx.emit(WorkspaceTabEvent::Close(workbench_tab_id));
            cx.notify();
        });
    }

    /// 批量关闭包含设置标签时，待全部持久目标提交成功后再经统一关闭门禁收起设置（保留脏稿确认）。
    ///
    /// @author kongweiguang
    fn close_preferences_tab_after_successful_batch(&mut self, cx: &mut Context<RootView>) {
        let Some(targets) = self.preferences_close_after_batch.as_ref() else {
            return;
        };
        let Some(controller) = self.workspace_controller.as_ref() else {
            return;
        };
        let snapshot = controller.snapshot();
        let targets_remain = targets
            .iter()
            .any(|target| snapshot.terminal_tabs.iter().any(|tab| tab.id() == target));
        if controller.pending_close_batch_remaining_count().is_some() || targets_remain {
            return;
        }
        self.preferences_close_after_batch = None;
        if !self.preferences_tab_open {
            return;
        }
        let preferences_tab_id = self.preferences_tab_id.clone();
        self.workspace_tabs_view.update(cx, |_, cx| {
            cx.emit(WorkspaceTabEvent::Close(preferences_tab_id));
            cx.notify();
        });
    }

    /// 分屏创建走唯一 open ACK，关闭则等待文件门禁或共享 deadline 下的资源回执后提交；controller 是标签状态唯一来源。
    /// Orphan 回执独立于布局操作代次，并与清理面板共用唯一资源退役入口。
    ///
    /// @author kongweiguang
    pub(super) fn handle_workspace_resource_operation(
        &mut self,
        operation: WorkspaceResourceOperation,
        cx: &mut Context<RootView>,
    ) {
        self.handle_workspace_resource_operation_with_focus(operation, None, None, cx);
    }

    /// 两类焦点票据随同一次资源任务持有；等待恢复 ACK 时借用同一 entry，只有原 operation 成功提交才可交接。
    /// 失败或未知清理继续保留原 owner，旧回执不能从当前选择重新取得焦点意图。
    ///
    /// @author kongweiguang
    fn handle_workspace_resource_operation_with_focus(
        &mut self,
        operation: WorkspaceResourceOperation,
        close_focus: Option<CloseSurvivorFocusIntent>,
        close_tab_focus: Option<CloseTabFocusIntent>,
        cx: &mut Context<RootView>,
    ) {
        if self.defer_transfer_resource_operation(
            operation.clone(),
            close_focus.clone(),
            close_tab_focus.clone(),
            cx,
        ) {
            return;
        }
        self.apply_workspace_resource_operation_with_focus(
            operation,
            close_focus,
            close_tab_focus,
            cx,
        );
    }

    /// 传输与可取消的文件草稿门禁先完成，再开始不可逆的工具和内容资源关闭。
    /// 扩展标签先交还其内容 owner 收尾，不能误用文件标签的空资源关闭路径。
    ///
    /// @author kongweiguang
    pub(super) fn apply_workspace_resource_operation_with_focus(
        &mut self,
        operation: WorkspaceResourceOperation,
        close_focus: Option<CloseSurvivorFocusIntent>,
        close_tab_focus: Option<CloseTabFocusIntent>,
        cx: &mut Context<RootView>,
    ) {
        if let WorkspaceResourceOperation::CloseTab {
            operation_id, tab, ..
        } = &operation
            && !matches!(
                tab.as_ref(),
                WorkspaceSessionTab::Terminal { .. } | WorkspaceSessionTab::Extension { .. }
            )
        {
            self.begin_workspace_file_tab_close(operation_id.clone(), tab.as_ref().clone(), cx);
            return;
        }
        if self.defer_plugin_tool_tab_close(
            &operation,
            close_focus.clone(),
            close_tab_focus.clone(),
            cx,
        ) {
            return;
        }
        if let WorkspaceResourceOperation::CloseTab {
            operation_id, tab, ..
        } = &operation
            && matches!(tab.as_ref(), WorkspaceSessionTab::Extension { .. })
        {
            self.begin_plugin_tab_close(operation_id.clone(), tab.id().clone(), cx);
            return;
        }
        let (operation_id, tab_id, pane_ids, remove_tab_layout_on_success) = match operation {
            WorkspaceResourceOperation::ClosePane {
                operation_id,
                tab_id,
                pane_id,
            } => (operation_id, tab_id, vec![pane_id], false),
            WorkspaceResourceOperation::CloseTab {
                operation_id,
                tab_id,
                pane_ids,
                ..
            } => (operation_id, tab_id, pane_ids, true),
            create @ WorkspaceResourceOperation::CreatePane { .. } => {
                self.begin_workspace_split(create, cx);
                return;
            }
        };

        let restore_pending = pane_ids
            .iter()
            .filter(|pane_id| {
                self.workspace_runtime.pane(pane_id).is_some_and(|pane| {
                    restore_close_action(
                        pane.phase,
                        pane.session_id.is_some(),
                        self.has_recorded_workspace_restore_admission(pane_id),
                    ) == RestoreCloseAction::WaitForAcknowledgement
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        if !restore_pending.is_empty() {
            // 只有 ClosePane 可携带 survivor 交接；沿既有 entry 保留来源，后续恢复 ACK 不再读取当前焦点。
            if pane_ids.len() == 1 && close_focus.is_some() {
                self.workspace_resource_operations
                    .entry(pane_ids[0].clone())
                    .or_insert_with(|| WorkspaceResourceOperationEntry::new(operation_id.clone()))
                    .retain_restore_close_focus(&operation_id, close_focus);
            }
            if remove_tab_layout_on_success
                && close_tab_focus.is_some()
                && let Some(pane_id) = pane_ids.first()
            {
                self.workspace_resource_operations
                    .entry(pane_id.clone())
                    .or_insert_with(|| WorkspaceResourceOperationEntry::new(operation_id.clone()))
                    .retain_restore_close_tab_focus(&operation_id, close_tab_focus);
            }
            for pane_id in &restore_pending {
                self.cancel_workspace_restore(pane_id);
            }
            self.status = Some(crate::locale::text(
                "正在取消终端启动；收到资源回执后继续关闭。",
                "Terminal startup is being cancelled. Close will continue after its resource receipt arrives.",
            ));
            self.refresh_workspace_views(cx);
            cx.notify();
            return;
        }

        // 恢复 ACK 或用户重试只消费同一 Close owner 的原始来源；不删除其它代次/仍属 split 的 entry。
        let retained_focus = pane_ids.first().and_then(|pane_id| {
            if remove_tab_layout_on_success {
                None
            } else {
                take_restore_close_focus(
                    &mut self.workspace_resource_operations,
                    pane_id,
                    &operation_id,
                )
            }
        });
        let close_focus = retained_focus.or(close_focus);
        let retained_tab_focus = pane_ids.first().and_then(|pane_id| {
            if remove_tab_layout_on_success {
                take_restore_close_tab_focus(
                    &mut self.workspace_resource_operations,
                    pane_id,
                    &operation_id,
                )
            } else {
                None
            }
        });
        let close_tab_focus = retained_tab_focus.or(close_tab_focus);

        let mut sessions_to_close = Vec::new();
        for pane_id in &pane_ids {
            let Some((phase, session_id, owner)) =
                self.workspace_runtime.pane(pane_id).map(|pane| {
                    (
                        pane.phase,
                        pane.session_id.clone(),
                        CleanupOwnerSnapshot {
                            tab_id: pane.tab_id.clone(),
                            pane_id: pane_id.clone(),
                            target: pane.target.clone(),
                            size: pane.size,
                            snapshot: pane.snapshot.clone(),
                            external_lease: pane.external_lease.clone(),
                            transient: pane.transient,
                        },
                    )
                })
            else {
                continue;
            };
            match restore_close_action(
                phase,
                session_id.is_some(),
                self.has_recorded_workspace_restore_admission(pane_id),
            ) {
                RestoreCloseAction::RemoveEmptyPane => {
                    // Invalidate prepaint callbacks before any sibling session close can yield.
                    self.cancel_workspace_restore(pane_id);
                    if phase == RuntimePanePhase::RestorePending {
                        let cancelled = match self.workspace_controller.as_mut() {
                            Some(controller) => cancel_unadmitted_restore_for_close(
                                &mut self.workspace_runtime,
                                controller,
                                pane_id,
                            ),
                            None => false,
                        };
                        if !cancelled {
                            self.complete_workspace_resource_failure(
                                &operation_id,
                                crate::locale::text(
                                    "未启动 pane 的取消状态无法核对，关闭未提交。",
                                    "The unstarted pane cancellation could not be verified; close was not committed.",
                                ),
                                cx,
                            );
                            return;
                        }
                    }
                    continue;
                }
                RestoreCloseAction::WaitForAcknowledgement => {
                    self.cancel_workspace_restore(pane_id);
                    self.status = Some(crate::locale::text(
                        "正在取消终端启动；收到资源回执后继续关闭。",
                        "Terminal startup is being cancelled. Close will continue after its resource receipt arrives.",
                    ));
                    cx.notify();
                    return;
                }
                RestoreCloseAction::Reject => {
                    self.complete_workspace_resource_failure(
                        &operation_id,
                        crate::locale::text(
                            "终端正在执行其它生命周期操作，关闭未提交。",
                            "A terminal is already in another lifecycle operation; close was not committed.",
                        ),
                        cx,
                    );
                    return;
                }
                RestoreCloseAction::CloseSession => {}
            }
            let Some(session_id) = session_id else {
                continue;
            };
            match self.workspace_runtime.begin_close(pane_id) {
                Ok(current) if current == session_id => {
                    sessions_to_close.push(SessionCloseRequest {
                        resource: WorkspaceCloseResource::Pane(pane_id.clone()),
                        session_id,
                        owner,
                    });
                }
                _ => {
                    let mut rollback_failed = false;
                    for started in &sessions_to_close {
                        if let WorkspaceCloseResource::Pane(started_pane) = &started.resource
                            && !matches!(
                                self.workspace_runtime
                                    .mark_close_failed(started_pane, &started.session_id),
                                Ok(true)
                            )
                        {
                            rollback_failed = true;
                        }
                    }
                    self.complete_workspace_resource_failure(
                        &operation_id,
                        if rollback_failed {
                            crate::locale::text(
                                "终端正在执行其它生命周期操作，关闭未提交且部分 pane 回滚状态失败。",
                                "A terminal is in another lifecycle operation; close was not committed and some pane rollback state failed.",
                            )
                        } else {
                            crate::locale::text(
                                "终端正在执行其它生命周期操作，关闭未提交。",
                                "A terminal is already in another lifecycle operation; close was not committed.",
                            )
                        },
                        cx,
                    );
                    return;
                }
            }
        }

        let orphan_ids = if remove_tab_layout_on_success {
            self.workspace_runtime
                .orphan_cleanup_for_tab(&tab_id)
                .map(|(session_id, _)| session_id.clone())
                .collect::<Vec<_>>()
        } else {
            pane_ids
                .iter()
                .flat_map(|pane_id| {
                    self.workspace_runtime
                        .orphan_cleanup_for_pane(pane_id)
                        .map(|(session_id, _)| session_id.clone())
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        for session_id in orphan_ids {
            if !sessions_to_close
                .iter()
                .any(|request: &SessionCloseRequest| request.session_id == session_id)
            {
                let Some(orphan) = self.workspace_runtime.orphan_cleanup(&session_id) else {
                    continue;
                };
                let owner = CleanupOwnerSnapshot {
                    tab_id: orphan.tab_id.clone(),
                    pane_id: orphan.pane_id.clone(),
                    target: Some(orphan.target.clone()),
                    size: orphan.size,
                    snapshot: orphan.snapshot.clone(),
                    external_lease: orphan.external_lease.clone(),
                    transient: orphan.transient,
                };
                let generation = match self.workspace_runtime.begin_orphan_cleanup(
                    &session_id,
                    crate::locale::text(
                        "正在关闭脱离工作区布局的终端资源。",
                        "Closing a terminal resource detached from its workspace layout.",
                    ),
                ) {
                    Ok(generation) => generation,
                    // 全局清理面板或另一项关闭已持有此 SessionId，避免重复 close。
                    Err(_) => continue,
                };
                sessions_to_close.push(SessionCloseRequest {
                    resource: WorkspaceCloseResource::Orphan { generation },
                    session_id,
                    owner,
                });
            }
        }

        let mut cancelled_work = QueueDropSummary::default();
        for request in &sessions_to_close {
            // 不可见 orphan 只在清理面板重试，关闭开始即可撤销输入与订阅；
            // 可见 pane 则把撤销推迟到真实 close 成功，失败或用户保留后终端仍要保持可交互。
            if matches!(request.resource, WorkspaceCloseResource::Orphan { .. }) {
                cancelled_work
                    .merge(self.cancel_workspace_session_input_for_close(&request.session_id, cx));
                if let Some(watcher) = self.session_watch_cancellations.remove(&request.session_id)
                {
                    watcher.cancel();
                }
                self.terminal_tools_runtime
                    .cancel_session(&request.session_id);
            }
        }
        self.refresh_workspace_orphan_cleanup(cx);

        if sessions_to_close.is_empty() {
            for pane_id in &pane_ids {
                if self
                    .workspace_runtime
                    .pane(pane_id)
                    .is_some_and(|pane| pane.session_id.is_none())
                    && self.workspace_runtime.remove_empty_pane(pane_id).is_err()
                {
                    self.complete_workspace_resource_failure(
                        &operation_id,
                        crate::locale::text(
                            "空 pane 仍由异步资源操作占用，关闭未提交。",
                            "An empty pane is still owned by an asynchronous resource operation; close was not committed.",
                        ),
                        cx,
                    );
                    return;
                }
            }
            let result = self
                .workspace_controller
                .as_mut()
                .map(|controller| controller.complete_resource_operation(&operation_id, Ok(())));
            match result {
                Some(Ok(_)) => {
                    self.update_runtime_layout_after_close(&tab_id, remove_tab_layout_on_success);
                    if remove_tab_layout_on_success {
                        self.note_close_batch_tab_success(&tab_id);
                    }
                    self.refresh_workspace_views(cx);
                    self.refresh_workspace_orphan_cleanup(cx);
                    self.complete_close_survivor_focus(close_focus, cx);
                    self.complete_close_tab_focus(close_tab_focus, cx);
                    self.persist_workspace_snapshot(cx);
                    if let Some(pane_id) = pane_ids.first() {
                        self.replay_failed_split_close_after_success(pane_id, &operation_id, cx);
                    }
                    self.advance_workspace_tab_close_batch(cx);
                    self.maybe_close_empty_secondary(cx);
                }
                Some(Err(error)) => self.status = Some(error.public_message().to_owned().into()),
                None => {}
            }
            cx.notify();
            return;
        }

        let services = self.services.clone();
        let executor = services.executor.clone();
        let session_service = services.sessions.clone();
        let close_deadline = if remove_tab_layout_on_success {
            SessionDeadline::from_std(self.plugin_tab_close_deadline(&tab_id))
        } else {
            SessionDeadline::now() + DEFAULT_SESSION_CLOSE_BUDGET
        };
        let completion_targets = sessions_to_close.clone();
        let operation_id_for_task = operation_id.clone();
        let cancelled_work_for_task = cancelled_work;
        cx.spawn(async move |this, cx| {
            let close_results = executor
                .run(move |_cancellation| async move {
                    Ok(close_sessions_until(
                        sessions_to_close,
                        close_deadline,
                        move |session_id, deadline| {
                            let sessions = session_service.clone();
                            async move {
                                sessions
                                    .close_until(session_id, deadline)
                                    .await
                                    .map_err(|error| error.public_message().to_owned())
                            }
                        },
                    )
                    .await)
                })
                .await;
            let close_results = match close_results {
                Ok(results) => results,
                Err(error) => completion_targets
                    .into_iter()
                    .map(|request| {
                        (request, Err(error.public_message().to_owned()))
                    })
                    .collect(),
            };
            let _ = this.update(cx, |root, cx| {
                let current_operation = root
                    .workspace_controller
                    .as_ref()
                    .and_then(|controller| controller.pending_resource_operation())
                    .is_some_and(|pending| pending.operation_id() == operation_id_for_task);
                if !current_operation {
                    // Controller 操作可能已换代，但孤立资源 close ACK 仍须按 owner generation 收敛。
                    for (request, result) in close_results {
                        let WorkspaceCloseResource::Orphan { generation } = request.resource
                        else {
                            continue;
                        };
                        root.apply_workspace_orphan_cleanup_result(
                            &request.session_id,
                            generation,
                            result,
                            cx,
                        );
                    }
                    root.refresh_workspace_orphan_cleanup(cx);
                    cx.notify();
                    return;
                }
                let mut failures: Vec<String> = Vec::new();
                let mut cancelled_work = cancelled_work_for_task;
                // 不可见 pane 的关闭失败已经转交 orphan owner，controller pending 随之丢弃；
                // 后续不能再按同一 operation 提交成功回执，否则会用“回执已过期”覆盖清理提示。
                let mut invisible_close_handed_to_orphan = false;
                for (request, result) in close_results {
                    let session_id = request.session_id;
                    match result {
                        Ok(()) => {
                            // 真实 close 已确认，才撤销仍在运行的 watch、输入与工具来源；
                            // 失败回执会保留它们，供用户保留终端后继续交互。
                            cancelled_work.merge(
                                root.cancel_workspace_session_input_for_close(&session_id, cx),
                            );
                            if let Some(watcher) =
                                root.session_watch_cancellations.remove(&session_id)
                            {
                                watcher.cancel();
                            }
                            root.terminal_tools_runtime
                                .cancel_session(&session_id);
                            let removed = match request.resource {
                                WorkspaceCloseResource::Pane(pane_id) => {
                                    let removed = matches!(
                                        root.workspace_runtime
                                            .remove_closed_session(&pane_id, &session_id),
                                        Ok(true)
                                    );
                                    if removed {
                                        root.mark_container_exec_target_dirty(&pane_id, cx);
                                    }
                                    removed
                                }
                                WorkspaceCloseResource::Orphan { generation } => {
                                    match root.apply_workspace_orphan_cleanup_result(
                                        &session_id,
                                        generation,
                                        Ok(()),
                                        cx,
                                    ) {
                                        OrphanCleanupCompletion::Removed => continue,
                                        OrphanCleanupCompletion::Retryable
                                        | OrphanCleanupCompletion::Stale => false,
                                    }
                                }
                            };
                            if removed {
                                if let Some(tools) = root.workspace_tools.remove(&session_id) {
                                    root.terminal_tools_runtime.cancel_source(tools.entity_id());
                                }
                                root.workspace_tool_subscriptions.remove(&session_id);
                                root.refresh_recordings_panel(cx);
                            } else {
                                failures.push(crate::locale::text(
                                    "终端已关闭，但 pane 运行态无法清理。",
                                    "The terminal closed, but its pane runtime could not be cleared.",
                                ).to_string());
                            }
                        }
                        Err(message) => {
                            let visible = SharedString::from(message);
                            match request.resource {
                                WorkspaceCloseResource::Pane(pane_id) => {
                                    let pane_retains_session = root
                                        .workspace_runtime
                                        .pane(&pane_id)
                                        .is_some_and(|pane| {
                                            pane.session_id.as_ref() == Some(&session_id)
                                        });
                                    if pane_retains_session {
                                        // 先回到可重试失败态，后续不可见移交与普通 Keep/Retry 都以该
                                        // 真实回执为前提，不能把仍在 Closing 的 pane 直接转交 orphan。
                                        let marked = root
                                            .workspace_runtime
                                            .mark_close_failed(&pane_id, &session_id);
                                        // 失败分屏转 ClosePane 后，候选不在任何已提交布局；
                                        // 若仍保留不可见的 Keep/Retry pending，保存、新建终端和退出都会被
                                        // 永久挡住。把 session 交给可见的 orphan 清理面板，并丢弃精确 pending。
                                        let pane_in_committed_layout = root
                                            .workspace_controller
                                            .as_ref()
                                            .is_some_and(|controller| {
                                                controller.snapshot().terminal_tabs.iter().any(|tab| {
                                                    tab.terminal_layout()
                                                        .is_some_and(|layout| layout.contains_pane(&pane_id))
                                                })
                                            });
                                        if matches!(marked, Ok(true))
                                            && !remove_tab_layout_on_success
                                            && !pane_in_committed_layout
                                        {
                                            let orphan_status = crate::locale::text(
                                                "关闭失败，终端已保留待清理；请在清理面板重试。",
                                                "Close failed; the terminal was retained for cleanup. Retry it from the cleanup panel.",
                                            );
                                            if let Ok(orphan_session) = root
                                                .workspace_runtime
                                                .move_close_failed_pane_to_orphan_cleanup(
                                                    &pane_id,
                                                    orphan_status.clone(),
                                                )
                                            {
                                                cancelled_work.merge(
                                                    root.cancel_workspace_session_input_for_close(
                                                        &orphan_session,
                                                        cx,
                                                    ),
                                                );
                                                if let Some(watcher) = root
                                                    .session_watch_cancellations
                                                    .remove(&orphan_session)
                                                {
                                                    watcher.cancel();
                                                }
                                                root.terminal_tools_runtime
                                                    .cancel_session(&orphan_session);
                                                root.discard_invisible_failed_close_pending(
                                                    &operation_id_for_task,
                                                    &pane_id,
                                                );
                                                root.mark_container_exec_target_dirty(&pane_id, cx);
                                                root.status = Some(orphan_status);
                                                root.refresh_workspace_views(cx);
                                                root.refresh_workspace_orphan_cleanup(cx);
                                                invisible_close_handed_to_orphan = true;
                                                continue;
                                            }
                                        }
                                        // CloseFailed 仍保留 session，关闭按钮和标签关闭都会重试同一操作；
                                        // 在 pane 文案里指明入口，避免用户只看到失败原因却找不到重试动作。
                                        let retry_message = SharedString::from(format!(
                                            "{visible}{}",
                                            crate::locale::text(
                                                "；请再次关闭该标签重试。",
                                                "; close this tab again to retry.",
                                            )
                                        ));
                                        let status_set = root
                                            .workspace_runtime
                                            .set_status(&pane_id, Some(retry_message));
                                        if !matches!(marked, Ok(true)) || status_set.is_err() {
                                            root.status = Some(crate::locale::text(
                                                "终端关闭失败，原 pane 仍保留会话，但重试状态更新未完成。",
                                                "Terminal close failed and the original pane retains its session, but retry state could not be fully updated.",
                                            ));
                                        }
                                    } else if let Some(target) = request.owner.target.clone() {
                                        let retained = root.workspace_runtime.retain_orphan_cleanup(
                                            OrphanCleanupInput {
                                                tab_id: request.owner.tab_id.clone(),
                                                pane_id: request.owner.pane_id.clone(),
                                                session_id: session_id.clone(),
                                                target,
                                                size: request.owner.size,
                                                snapshot: request.owner.snapshot.clone(),
                                                status: visible.clone(),
                                                external_lease: request.owner.external_lease.clone(),
                                                transient: request.owner.transient,
                                            },
                                        );
                                        let cleanup_owner_still_exists = root
                                            .workspace_runtime
                                            .orphan_cleanup(&session_id)
                                            .is_some()
                                            || root.workspace_runtime.panes().any(
                                                |(_, pane)| {
                                                    pane.session_id.as_ref() == Some(&session_id)
                                                },
                                            );
                                        if retained.is_err() && !cleanup_owner_still_exists {
                                            failures.push(crate::locale::text(
                                                "终端关闭失败且原资源 owner 无法恢复；关闭操作未提交。",
                                                "Terminal close failed and its original resource owner could not be restored; the workspace close was not committed.",
                                            ).to_string());
                                        }
                                    } else {
                                        failures.push(crate::locale::text(
                                            "终端关闭失败，原 pane 缺少可恢复的目标信息。",
                                            "Terminal close failed and its pane has no target metadata for cleanup recovery.",
                                        ).to_string());
                                    }
                                }
                                WorkspaceCloseResource::Orphan { generation } => {
                                    if root.apply_workspace_orphan_cleanup_result(
                                        &session_id,
                                        generation,
                                        Err(visible.to_string()),
                                        cx,
                                    ) == OrphanCleanupCompletion::Stale
                                    {
                                        failures.push(crate::locale::text(
                                            "终端关闭失败，原清理 owner 已变化；资源仍保留待核对。",
                                            "Terminal close failed after its cleanup owner changed; the resource remains pending review.",
                                        ).to_string());
                                    }
                                }
                            }
                            failures.push(visible.to_string());
                        }
                    }
                }
                if invisible_close_handed_to_orphan {
                    // 该 ClosePane 的唯一 pending 已在移交时丢弃，不能再用原 operation 提交回执。
                    root.refresh_workspace_orphan_cleanup(cx);
                    cx.notify();
                    return;
                }
                if !failures.is_empty() {
                    let operation_result = root
                        .workspace_controller
                        .as_mut()
                        .map(|controller| {
                            controller.complete_resource_operation(
                                &operation_id_for_task,
                                Err(WorkspaceRestoreFailure::ResourceFailure),
                            )
                        });
                    if let Some(Err(error)) = operation_result {
                        failures.push(error.public_message().to_owned());
                    }
                    let mut message = failures.join(" · ");
                    if cancelled_work.commands > 0 {
                        message.push_str(&format!(
                            "；关闭期间取消了 {} 项未发送工作（输入 {} 条，{} 字节）。",
                            cancelled_work.commands,
                            cancelled_work.input_events,
                            cancelled_work.input_bytes,
                        ));
                    }
                    if let Some(remaining) = root
                        .workspace_controller
                        .as_ref()
                        .and_then(|controller| controller.pending_close_batch_remaining_count())
                    {
                        message.push_str(&crate::locale::text(
                            format!(
                                " 批量关闭已停止，仍有 {remaining} 个目标保留；再次执行同一关闭操作可重试剩余目标。"
                            ),
                            format!(
                                " Batch close stopped with {remaining} targets retained; run the same close action again to retry the remaining targets."
                            ),
                        ));
                    }
                    // 失败 ClosePane 的显式重试入口就是再次关闭该标签；摘要必须指向它，
                    // 否则用户只能看到失败原因却不知道如何继续真实资源回收。
                    if root
                        .workspace_controller
                        .as_ref()
                        .and_then(|controller| controller.pending_resource_operation())
                        .is_some_and(|operation| {
                            matches!(operation, WorkspaceResourceOperation::ClosePane { .. })
                        })
                    {
                        message.push_str(&crate::locale::text(
                            " 请再次关闭该标签重试。",
                            " Close this tab again to retry.",
                        ));
                    }
                    root.status = Some(SharedString::from(message));
                    root.refresh_workspace_views(cx);
                    root.refresh_workspace_orphan_cleanup(cx);
                    cx.notify();
                    return;
                }

                let mut removal_error = None;
                for pane_id in &pane_ids {
                    if root.workspace_runtime.pane(pane_id).is_some_and(|pane| pane.session_id.is_none()) {
                        root.cancel_workspace_restore(pane_id);
                        if root.workspace_runtime.remove_empty_pane(pane_id).is_err() {
                            removal_error = Some(crate::locale::text(
                                "空 pane 无法从运行态清理。",
                                "An empty pane could not be removed from runtime state.",
                            ));
                            break;
                        }
                    }
                }
                if let Some(error) = removal_error {
                    root.complete_workspace_resource_failure(&operation_id_for_task, error, cx);
                    return;
                }

                let result = root
                    .workspace_controller
                    .as_mut()
                    .map(|controller| {
                        controller.complete_resource_operation(&operation_id_for_task, Ok(()))
                    });
                match result {
                    Some(Ok(_)) => {
                        root.update_runtime_layout_after_close(
                            &tab_id,
                            remove_tab_layout_on_success,
                        );
                        if remove_tab_layout_on_success {
                            root.note_close_batch_tab_success(&tab_id);
                        }
                        root.status = (cancelled_work.commands > 0).then(|| {
                            SharedString::from(format!(
                                "终端已关闭；取消了 {} 项未发送工作（输入 {} 条，{} 字节）。",
                                cancelled_work.commands,
                                cancelled_work.input_events,
                                cancelled_work.input_bytes,
                            ))
                        });
                        root.refresh_workspace_views(cx);
                        root.refresh_workspace_orphan_cleanup(cx);
                        root.complete_close_survivor_focus(close_focus, cx);
                        root.complete_close_tab_focus(close_tab_focus, cx);
                        root.persist_workspace_snapshot(cx);
                        if let Some(pane_id) = pane_ids.first() {
                            root.replay_failed_split_close_after_success(
                                pane_id,
                                &operation_id_for_task,
                                cx,
                            );
                        }
                        root.advance_workspace_tab_close_batch(cx);
                        root.maybe_close_empty_secondary(cx);
                    }
                    Some(Err(error)) => {
                        root.status = Some(error.public_message().to_owned().into());
                        root.refresh_workspace_views(cx);
                    }
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 文件标签先通过共享编辑器脏状态门禁；Entity 更新无同步错误结果，关闭决定由事件回报。
    ///
    /// @author kongweiguang
    fn begin_workspace_file_tab_close(
        &mut self,
        operation_id: String,
        tab: WorkspaceSessionTab,
        cx: &mut Context<RootView>,
    ) {
        let tab_id = tab.id().clone();
        if !self.prepare_transfer_panes_for_close(std::slice::from_ref(&tab_id), cx) {
            self.complete_workspace_resource_failure(
                &operation_id,
                crate::locale::text(
                    "传输任务正在加入队列，请等待受理结果后重试关闭。",
                    "Transfer tasks are being queued. Wait for the result and retry closing.",
                ),
                cx,
            );
            return;
        }
        if matches!(tab, WorkspaceSessionTab::FileWorkspace { .. }) {
            let endpoints = self.workspace_files.host_document_endpoints(&tab_id);
            if let Some(editor) = self.file_editor_workspace.clone() {
                editor.update(cx, |editor, cx| {
                    editor.request_workspace_group_close(operation_id, endpoints, cx)
                });
            } else {
                self.close_guarded_nonterminal_tab(operation_id, tab_id, cx);
            }
            return;
        }
        let endpoint = self.workspace_files.file_endpoint(&tab_id);
        let needs_editor_guard = matches!(&tab, WorkspaceSessionTab::WorkspaceFile { .. })
            && endpoint.as_ref().is_some_and(|endpoint| {
                !self
                    .workspace_files
                    .has_other_workspace_file_endpoint(&tab_id, endpoint)
                    && self.file_editor_workspace.as_ref().is_some_and(|editor| {
                        editor
                            .read(cx)
                            .workspace_projection()
                            .tabs
                            .iter()
                            .any(|file| &file.endpoint == endpoint)
                    })
            });
        if needs_editor_guard
            && let (Some(endpoint), Some(editor)) = (endpoint, self.file_editor_workspace.clone())
        {
            editor.update(cx, |workspace, cx| {
                workspace.request_workspace_close(endpoint.clone(), operation_id.clone(), cx);
            });
            return;
        }
        self.close_guarded_nonterminal_tab(operation_id, tab_id, cx);
    }

    /// 编辑器明确未关闭时撤销候选并保留文档/lease，不能把用户取消留成阻断后续导航的资源失败。
    /// 草稿确认后才回收工具并提交工作区；未知写入仍由编辑器自身的保存门禁持有。
    pub(super) fn handle_workspace_file_close_result(
        &mut self,
        operation_id: String,
        endpoint: FileEndpoint,
        closed: bool,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        let pending = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation())
            .cloned();
        let Some(WorkspaceResourceOperation::CloseTab {
            operation_id: pending_id,
            tab,
            ..
        }) = pending
        else {
            return;
        };
        if pending_id != operation_id
            || !matches!(tab.as_ref(), WorkspaceSessionTab::WorkspaceFile { .. })
            || self.workspace_files.file_endpoint(tab.id()).as_ref() != Some(&endpoint)
        {
            return;
        }
        if !closed {
            self.plugin_tab_close_deadlines.remove(tab.id());
            if let Some(controller) = self.workspace_controller.as_mut() {
                cancel_unclosed_file_tab_operation(controller, &operation_id, tab.id());
            }
            self.pending_close_batch_focus = None;
            self.sftp_workbench_close_after_batch = None;
            self.preferences_close_after_batch = None;
            self.status = Some(crate::locale::text(
                "文件标签关闭已取消或未完成；工作区仍保留原标签。",
                "File tab close was cancelled or did not complete; the workspace tab was kept.",
            ));
            self.refresh_workspace_views(cx);
            cx.notify();
            return;
        }
        let was_active = self.nonterminal_workspace_tab_is_visible(tab.id());
        self.close_guarded_nonterminal_tab(operation_id, tab.id().clone(), cx);
        if was_active {
            self.activate_current_workspace_surface_after_close(window, cx);
        }
    }

    /// 整组关闭回执只结算原宿主资源操作，取消不能留下阻断导航的候选。
    /// @author kongweiguang
    pub(super) fn handle_workspace_file_group_close_result(
        &mut self,
        operation_id: String,
        closed: bool,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        let pending = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation())
            .cloned();
        let Some(WorkspaceResourceOperation::CloseTab {
            operation_id: current,
            tab,
            ..
        }) = pending
        else {
            return;
        };
        if current != operation_id
            || !matches!(tab.as_ref(), WorkspaceSessionTab::FileWorkspace { .. })
        {
            return;
        }
        if !closed {
            self.plugin_tab_close_deadlines.remove(tab.id());
            if let Some(controller) = self.workspace_controller.as_mut() {
                cancel_unclosed_file_tab_operation(controller, &operation_id, tab.id());
            }
            self.pending_close_batch_focus = None;
            self.sftp_workbench_close_after_batch = None;
            self.preferences_close_after_batch = None;
            self.status = Some(crate::locale::text(
                "文件工作区关闭已取消或未完成，内容仍保留。",
                "Closing the file workspace was cancelled or did not complete. Its contents were kept.",
            ));
            self.refresh_workspace_views(cx);
            cx.notify();
            return;
        }
        let visible = self.nonterminal_workspace_tab_is_visible(tab.id());
        self.close_guarded_nonterminal_tab(operation_id, tab.id().clone(), cx);
        if visible {
            self.activate_current_workspace_surface_after_close(window, cx);
        }
    }

    /// generation 在取消后仍存在，是 RestorePending 等待旧 ACK 的保守证据；裸占位只有两份记录都缺席才未准入。
    ///
    /// @author kongweiguang
    fn has_recorded_workspace_restore_admission(&self, pane_id: &PaneId) -> bool {
        self.workspace_restore_generations.contains_key(pane_id)
            || self.workspace_restore_cancellations.contains_key(pane_id)
    }

    /// 只撤销尚未准入真实 restore 的候选分屏；精确身份、无会话 owner 和无孤儿资源是安全前提。
    ///
    /// @author kongweiguang
    pub(super) fn cancel_unadmitted_workspace_split(
        &mut self,
        preview: &SplitCandidatePreview,
        cx: &mut Context<RootView>,
    ) -> bool {
        let preview_is_current = self
            .pending_workspace_split_preview(cx)
            .is_some_and(|(current, _, _)| current == *preview);
        if !preview_is_current {
            return false;
        }
        let Some(owner) = self.workspace_resource_operations.get(&preview.pane_id) else {
            return false;
        };
        if owner.operation_id() != preview.operation_id {
            return false;
        }
        let pane_phase = self
            .workspace_runtime
            .pane(&preview.pane_id)
            .filter(|pane| pane.tab_id == preview.tab_id && pane.session_id.is_none())
            .map(|pane| pane.phase);
        let pane_is_empty_candidate = matches!(
            pane_phase,
            Some(RuntimePanePhase::RestorePending | RuntimePanePhase::RestoreFailed)
        );
        let has_no_resources = self
            .workspace_runtime
            .has_no_session_or_orphan(&preview.pane_id);
        // open 任务已经失败结束时不会再有清理回执；此时允许用户取消空白候选。
        // 仍在途的测量/恢复必须继续等待真实 ACK，不能把“已放行”误当成资源已回收。
        let completed_failure =
            pane_phase == Some(RuntimePanePhase::RestoreFailed) && has_no_resources;
        if owner.split_measurement_started() && !completed_failure {
            self.status = Some(crate::locale::text(
                "分屏恢复已经开始，不能撤销正在等待的资源操作。",
                "Split restoration has started and its in-flight resource operation cannot be cancelled.",
            ));
            cx.notify();
            return true;
        }
        if owner.cancel_requested() || owner.deferred_close.is_some() {
            self.status = Some(crate::locale::text(
                "分屏已由关闭操作接管，请等待清理回执。",
                "A close operation already owns this split; wait for its cleanup receipt.",
            ));
            cx.notify();
            return true;
        }
        if !pane_is_empty_candidate || !has_no_resources {
            self.status = Some(crate::locale::text(
                "分屏资源已进入恢复或清理阶段，不能直接取消；请等待状态回执。",
                "Split resources are restoring or cleaning up and cannot be discarded; wait for their status receipt.",
            ));
            cx.notify();
            return true;
        }

        // 未准入时没有异步 restore owner；先退役代次，再清理空占位和 reducer 候选。
        self.cancel_workspace_restore(&preview.pane_id);
        if !matches!(
            self.workspace_runtime.remove_empty_pane(&preview.pane_id),
            Ok(true)
        ) {
            self.status = Some(crate::locale::text(
                "候选分屏仍由运行态占用，尚未取消；可重试取消或检查工作区状态。",
                "The candidate pane is still owned by runtime state and was not cancelled; retry or inspect the workspace state.",
            ));
            cx.notify();
            return true;
        }
        let discarded = self
            .workspace_controller
            .as_mut()
            .is_some_and(|controller| controller.discard_pending_resource_operation());
        if !discarded {
            self.status = Some(crate::locale::text(
                "分屏候选已清理，但 controller 操作代次变化；请刷新工作区核对。",
                "The candidate pane was cleared, but the controller operation changed; refresh the workspace to reconcile it.",
            ));
            self.refresh_workspace_views(cx);
            cx.notify();
            return true;
        }
        self.workspace_resource_operations.remove(&preview.pane_id);
        // 当前候选被用户撤销后，队列中的其余目标也不再启动，避免静默残留进行中状态。
        self.discard_split_batch_for_pane(&preview.pane_id, cx);
        self.status = Some(crate::locale::text(
            "已取消新分屏，原终端保持不变。",
            "The new split was cancelled; the original terminal is unchanged.",
        ));
        self.refresh_workspace_views(cx);
        self.refresh_workspace_orphan_cleanup(cx);
        cx.notify();
        true
    }

    /// 已结束失败的空白候选不会再产生清理回执；只要仍有 session 或 orphan owner，
    /// 就必须等待真实资源回执，不能把界面解除误当成资源已回收。
    /// @author kongweiguang
    fn failed_split_candidate_without_resources(&self, pane_id: &PaneId) -> bool {
        self.workspace_runtime.pane(pane_id).is_some_and(|pane| {
            pane.phase == RuntimePanePhase::RestoreFailed && pane.session_id.is_none()
        }) && self.workspace_runtime.has_no_session_or_orphan(pane_id)
    }

    /// Ready 后的收尾失败已经结束 CreatePane 的资源创建，不会再产生清理 ACK。
    /// 写回 controller 失败并停止批量队列，让候选显示可关闭/可重试状态而不是锁住宿主。
    /// 批量摘要使用调用方传入的真实失败原因，而不是调用时可能仍是“正在启动”的旧 status。
    /// 返回是否确实中止了批量队列，调用方据此避免后续 cleanup 回投覆盖批量摘要。
    ///
    /// @author kongweiguang
    pub(super) fn fail_workspace_split_after_ready(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        reason: SharedString,
        cx: &mut Context<RootView>,
    ) -> bool {
        if let Some(controller) = self.workspace_controller.as_mut() {
            controller.fail_pending_create_pane(
                tab_id,
                pane_id,
                WorkspaceRestoreFailure::ResourceFailure,
            );
        }
        let batch_aborted = self.abort_split_batch_for_pane(pane_id, Some(reason), cx);
        self.refresh_workspace_views(cx);
        cx.notify();
        batch_aborted
    }

    /// 已结束失败的 CreatePane 候选若只剩界面占位，就不再以“未完成资源”阻塞其它结构操作。
    /// 只有精确 pending、匹配 entry 且运行态确实无 session/orphan 时才丢弃。
    ///
    /// @author kongweiguang
    pub(super) fn discard_unresourced_failed_split_candidate(
        &mut self,
        cx: &mut Context<RootView>,
    ) -> bool {
        let Some((operation_id, tab_id, pane_id)) = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.retry_pending_resource_operation())
            .and_then(|operation| match operation {
                WorkspaceResourceOperation::CreatePane {
                    operation_id,
                    tab_id,
                    pane,
                    ..
                } => Some((operation_id, tab_id, pane.id)),
                WorkspaceResourceOperation::ClosePane { .. }
                | WorkspaceResourceOperation::CloseTab { .. } => None,
            })
        else {
            return false;
        };
        if !self.workspace_runtime.has_no_session_or_orphan(&pane_id) {
            return false;
        }
        if let Some(entry) = self.workspace_resource_operations.get(&pane_id) {
            // 已有关闭意图的候选由 deferred close 自己收尾，自动丢弃不能抢走焦点票据。
            if entry.operation_id() != operation_id || entry.cancel_requested() {
                return false;
            }
        }
        let mut failed_candidate_status = None;
        let pane_is_failed_candidate = match self.workspace_runtime.pane(&pane_id) {
            None => false,
            Some(pane)
                if pane.tab_id == tab_id && pane.phase == RuntimePanePhase::RestoreFailed =>
            {
                failed_candidate_status = pane.status.clone();
                true
            }
            Some(_) => return false,
        };

        self.cancel_workspace_restore(&pane_id);
        if pane_is_failed_candidate
            && !matches!(self.workspace_runtime.remove_empty_pane(&pane_id), Ok(true))
        {
            return false;
        }
        let discarded = self
            .workspace_controller
            .as_mut()
            .is_some_and(|controller| {
                controller.discard_pending_resource_operation_if(&operation_id);
                controller.pending_resource_operation().is_none()
            });
        if !discarded {
            return false;
        }
        if self
            .workspace_resource_operations
            .get(&pane_id)
            .is_some_and(|entry| entry.operation_id() == operation_id)
        {
            self.workspace_resource_operations.remove(&pane_id);
        }
        self.discard_split_batch_for_pane(&pane_id, cx);
        // 失败候选被自动丢弃后，原 pane 的创建/取消文案与批量中止摘要都不再指向可达对象；
        // 只清精确匹配的文案，避免抹掉用户后来触发的其它操作提示。
        self.clear_discarded_split_status(failed_candidate_status.as_ref());
        self.refresh_workspace_views(cx);
        cx.notify();
        true
    }

    /// 丢弃空白失败候选后清掉同一候选留下的分屏摘要；共享批次中止摘要单独记录，
    /// 以免仅凭字符串前缀猜测而误清其它状态。
    ///
    /// @author kongweiguang
    fn clear_discarded_split_status(&mut self, candidate_status: Option<&SharedString>) {
        let abort_status = self.split_batch_abort_status.take();
        let matches = self.status.as_ref().is_some_and(|status| {
            candidate_status.is_some_and(|candidate| candidate == status)
                || abort_status.as_ref().is_some_and(|abort| abort == status)
                || is_split_creation_status(status.as_ref())
        });
        if matches {
            self.status = None;
        }
    }

    /// 失败 ClosePane 放弃分屏后，占位“重试恢复”、pane 关闭和 tab 关闭必须回到同一失败操作，
    /// 不能新建第二条关闭管线；未收到失败回执的在途关闭仍只能等待，避免并发重复关闭。
    ///
    /// @author kongweiguang
    pub(super) fn retry_failed_close_pane_for_target(
        &self,
        tab_id: &TabId,
        pane_id: &PaneId,
    ) -> Option<WorkspaceResourceOperation> {
        self.workspace_controller
            .as_ref()
            .and_then(|controller| controller.retry_pending_resource_operation())
            .filter(|operation| {
                matches!(
                    operation,
                    WorkspaceResourceOperation::ClosePane {
                        tab_id: pending_tab,
                        pane_id: pending_pane,
                        ..
                    } if pending_tab == tab_id && pending_pane == pane_id
                )
            })
    }

    /// 标签级关闭命中失败 ClosePane 时，成功回执必须继续关闭余下 pane；先把 Tab 意图
    /// 和标签焦点票据挂到该 pane 的 entry。entry 缺失时按同一 operation_id 新建，
    /// 使普通 ClosePane 失败也能在成功重试后重放标签关闭。
    ///
    /// @author kongweiguang
    fn retain_failed_close_tab_intent(
        &mut self,
        operation: &WorkspaceResourceOperation,
        close_tab_focus: Option<CloseTabFocusIntent>,
    ) -> bool {
        let WorkspaceResourceOperation::ClosePane {
            operation_id,
            tab_id,
            pane_id,
        } = operation
        else {
            return false;
        };
        self.workspace_resource_operations
            .entry(pane_id.clone())
            .or_insert_with(|| WorkspaceResourceOperationEntry::new(operation_id.clone()))
            .retain_tab_close_after_failed_pane(operation_id, tab_id, close_tab_focus)
    }

    /// 不可见 pane 的关闭失败已交给 orphan 清理面板后，精确丢弃 controller pending、
    /// 对应 entry 及关闭焦点票据；资源门禁必须一起释放，不能留下用户看不见的永久 Closing。
    ///
    /// @author kongweiguang
    fn discard_invisible_failed_close_pending(&mut self, operation_id: &str, pane_id: &PaneId) {
        let discarded = self
            .workspace_controller
            .as_mut()
            .is_some_and(|controller| {
                controller.discard_pending_resource_operation_if(operation_id);
                controller.pending_resource_operation().is_none()
            });
        if self
            .workspace_resource_operations
            .get(pane_id)
            .is_some_and(|entry| entry.operation_id() == operation_id)
        {
            self.workspace_resource_operations.remove(pane_id);
        }
        if discarded {
            // 精确 close 的焦点票据已经随 entry 失效；继续保留只会被后来的关闭错误复用。
            self.pending_close_tab_confirmation_focus = None;
            self.pending_close_batch_focus = None;
        }
    }

    /// 已收到失败回执的关闭允许用户明确保留终端/标签：只丢弃 controller pending、匹配 entry
    /// 与焦点票据，不关闭真实 session。随后保存、新建终端和退出准备恢复可用，用户仍可再次普通关闭。
    ///
    /// @author kongweiguang
    pub(super) fn keep_failed_close_operation(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        keep_tab: bool,
        cx: &mut Context<RootView>,
    ) -> bool {
        let Some(operation) = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation())
            .cloned()
        else {
            return false;
        };
        let (operation_id, retained_panes) = match (&operation, keep_tab) {
            (
                WorkspaceResourceOperation::ClosePane {
                    operation_id,
                    tab_id: pending_tab,
                    pane_id: pending_pane,
                },
                false,
            ) if pending_tab == tab_id && pending_pane == pane_id => {
                (operation_id.clone(), vec![pane_id.clone()])
            }
            (
                WorkspaceResourceOperation::CloseTab {
                    operation_id,
                    tab_id: pending_tab,
                    pane_ids,
                    ..
                },
                true,
            ) if pending_tab == tab_id && pane_ids.contains(pane_id) => {
                (operation_id.clone(), pane_ids.clone())
            }
            _ => return false,
        };
        let failed_receipt_arrived = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.retry_pending_resource_operation())
            .is_some_and(|failed| failed.operation_id() == operation_id);
        if !failed_receipt_arrived {
            self.status = Some(crate::locale::text(
                "关闭仍在等待资源回执，暂不能保留；请等待关闭结果。",
                "Close is still waiting for its resource receipt and cannot be kept yet; wait for the close result.",
            ));
            cx.notify();
            return false;
        }
        // 保留必须建立在真实失败回执之上；任一目标仍在 Closing 或仍是活动 session 时拒绝，
        // 避免丢弃在途回执后把 pane 永久留在 Closing。
        let all_targets_keepable = retained_panes.iter().all(|retained_pane| {
            self.workspace_runtime
                .pane(retained_pane)
                .is_none_or(|pane| {
                    pane.phase == RuntimePanePhase::CloseFailed
                        || (pane.session_id.is_none() && pane.phase != RuntimePanePhase::Closing)
                })
        });
        if !all_targets_keepable {
            self.status = Some(crate::locale::text(
                "关闭仍在进行，暂不能保留终端；请等待资源回执。",
                "Close is still in progress and the terminal cannot be kept yet; wait for the resource receipt.",
            ));
            cx.notify();
            return false;
        }
        let discarded = self
            .workspace_controller
            .as_mut()
            .is_some_and(|controller| {
                controller.discard_pending_resource_operation_if(&operation_id);
                controller.pending_resource_operation().is_none()
            });
        if !discarded {
            return false;
        }
        for retained_pane in retained_panes {
            if self
                .workspace_resource_operations
                .get(&retained_pane)
                .is_some_and(|entry| entry.operation_id() == operation_id)
            {
                self.workspace_resource_operations.remove(&retained_pane);
            }
            if self
                .workspace_runtime
                .keep_close_failed_pane(&retained_pane)
            {
                // 关闭发起时刻意保留 watch/input，但其它路径仍可能已拆掉绑定；
                // Keep 后统一补建输入绑定并补读一次快照，避免终端显示存活却无法输入或刷新。
                self.restore_kept_workspace_pane_input(tab_id, &retained_pane, cx);
            }
        }
        // 失败关闭的确认/批次焦点票据与临时标签延迟收起标记已无对应操作，
        // 继续保留会让后续无关关闭错误复用旧焦点或顺带关掉 SFTP 工作台与设置标签。
        self.pending_close_tab_confirmation_focus = None;
        self.pending_close_batch_focus = None;
        self.sftp_workbench_close_after_batch = None;
        self.preferences_close_after_batch = None;
        self.status = Some(if keep_tab {
            crate::locale::text(
                "已保留标签与其中的终端；关闭操作已放弃。",
                "The tab and its terminals were kept; the close action was abandoned.",
            )
        } else {
            crate::locale::text(
                "已保留终端；关闭操作已放弃。",
                "The terminal was kept; the close action was abandoned.",
            )
        });
        self.refresh_workspace_views(cx);
        self.refresh_workspace_orphan_cleanup(cx);
        cx.notify();
        true
    }

    /// 只读核对失败 CreatePane 的完整身份；Ready 收尾失败与 deferred close 共用同一判定，
    /// 在途候选不会被误当成已结束失败而提前关闭资源。
    fn failed_split_pending_matches(
        &self,
        operation_id: &str,
        tab_id: &TabId,
        pane_id: &PaneId,
    ) -> bool {
        self.workspace_controller
            .as_ref()
            .and_then(|controller| controller.retry_pending_resource_operation())
            .is_some_and(|operation| {
                matches!(
                    operation,
                    WorkspaceResourceOperation::CreatePane {
                        operation_id: pending_id,
                        tab_id: pending_tab,
                        pane,
                        ..
                    } if pending_id == operation_id
                        && pending_tab == *tab_id
                        && pane.id == *pane_id
                )
            })
    }

    /// 失败候选仍有 retained session/orphan 时，把原 CreatePane 精确替换为 ClosePane，
    /// 让真实资源走既有 CloseSession 生命周期；关闭成功后再重放原关闭意图。
    /// 任一身份不匹配都保留原状态，避免误关其它代次资源。
    ///
    /// @author kongweiguang
    fn abandon_failed_split_with_resources(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        operation_id: &str,
        cx: &mut Context<RootView>,
    ) -> bool {
        let pending_matches = self.failed_split_pending_matches(operation_id, tab_id, pane_id);
        let entry_matches = self
            .workspace_resource_operations
            .get(pane_id)
            .is_some_and(|entry| entry.operation_id() == operation_id && entry.cancel_requested());
        if !pending_matches || !entry_matches {
            return false;
        }
        let Some((intent, close_focus, close_tab_focus)) = self
            .workspace_resource_operations
            .get_mut(pane_id)
            .and_then(|entry| {
                entry.take_deferred_close_after_cleanup_with_focus(operation_id, true)
            })
        else {
            return false;
        };
        let Some(operation) = self.workspace_controller.as_mut().and_then(|controller| {
            controller.replace_failed_create_pane_with_close(tab_id, pane_id, operation_id)
        }) else {
            // 控制器状态已经换代时不能丢失用户关闭意图，把票据放回原 entry 等待重试。
            self.workspace_resource_operations.insert(
                pane_id.clone(),
                WorkspaceResourceOperationEntry::new_deferred_close(
                    operation_id.to_owned(),
                    intent,
                    close_focus,
                    close_tab_focus,
                ),
            );
            return false;
        };
        self.workspace_resource_operations.insert(
            pane_id.clone(),
            WorkspaceResourceOperationEntry::new_deferred_close(
                operation.operation_id().to_owned(),
                intent,
                close_focus,
                close_tab_focus,
            ),
        );
        self.apply_workspace_resource_operation_with_focus(operation, None, None, cx);
        true
    }

    /// ClosePane 成功后重放失败分屏的原始关闭意图；票据只从精确 entry 取一次，
    /// 迟到或重复成功回执不能再次关闭其它 pane。
    ///
    /// @author kongweiguang
    fn replay_failed_split_close_after_success(
        &mut self,
        pane_id: &PaneId,
        operation_id: &str,
        cx: &mut Context<RootView>,
    ) {
        let Some((intent, close_focus, close_tab_focus)) = self
            .workspace_resource_operations
            .get_mut(pane_id)
            .and_then(|entry| {
                entry.take_deferred_close_after_cleanup_with_focus(operation_id, true)
            })
        else {
            return;
        };
        self.workspace_resource_operations.remove(pane_id);
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(window_handle, move |_, window, app| {
                let _ = this.update(app, |root, cx| {
                    root.replay_deferred_workspace_close(
                        intent,
                        close_focus,
                        close_tab_focus,
                        window,
                        cx,
                    );
                });
            });
        })
        .detach();
    }

    /// Split 独占 reducer 资源槽时先保留关闭意图与原始焦点代次；仅首个请求捕获，重复请求不能升级或替换来源。
    /// 未测量候选可立即撤销；已测量但 open 任务已失败结束的空白候选也立即收尾，其余在途创建仍等待真实 ACK。
    ///
    /// @author kongweiguang
    pub(super) fn defer_workspace_split_close_intent(
        &mut self,
        intent: WorkspaceDeferredCloseIntent,
        close_confirmed: bool,
        keyboard_close_focus: Option<&FocusHandle>,
        tab_close_focus_override: Option<Option<CloseTabFocusIntent>>,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) -> bool {
        let pending = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation())
            .and_then(|operation| match operation {
                WorkspaceResourceOperation::CreatePane {
                    operation_id,
                    tab_id,
                    source_pane_id,
                    pane,
                    ..
                } => Some((
                    operation_id.clone(),
                    tab_id.clone(),
                    source_pane_id.clone(),
                    pane.id.clone(),
                )),
                // 只有尚未完成的 CreatePane 需要在这里保存关闭意图；failed ClosePane/CloseTab
                // 已由显式重试入口接管，重复关闭不能再次替换为另一项操作。
                WorkspaceResourceOperation::ClosePane { .. }
                | WorkspaceResourceOperation::CloseTab { .. } => None,
            });
        let Some((operation_id, split_tab_id, source_pane_id, split_pane_id)) = pending else {
            return false;
        };
        if intent.targets_split(&split_tab_id, &source_pane_id, &split_pane_id) {
            // 用户关闭来源、候选或整个标签时，批量队列无法继续，先收起队列再沿用原关闭门禁。
            self.discard_split_batch_for_pane(&source_pane_id, cx);
        }
        if !intent.targets_split(&split_tab_id, &source_pane_id, &split_pane_id) {
            self.status = Some(crate::locale::text(
                "分屏正在创建；此关闭尚未执行，也没有取消分屏，请稍后重试。",
                "A split is being created. This close was not applied and did not cancel it; retry when it finishes.",
            ));
            cx.notify();
            return true;
        }
        let Some(entry) = self.workspace_resource_operations.get(&split_pane_id) else {
            self.status = Some(crate::locale::text(
                "分屏操作记录无法核对；资源未取消，请稍后重试关闭。",
                "The split operation record could not be verified. Resources were not cancelled; retry close later.",
            ));
            cx.notify();
            return true;
        };
        if entry.operation_id() != operation_id.as_str() {
            self.status = Some(crate::locale::text(
                "分屏操作代次无法核对；资源未取消，请稍后重试关闭。",
                "The split operation generation could not be verified. Resources were not cancelled; retry close later.",
            ));
            cx.notify();
            return true;
        }
        if !close_confirmed {
            if entry.cancel_requested() {
                self.status = Some(crate::locale::text(
                    "已有关闭操作正在等待分屏清理；请先完成该操作。",
                    "A close is already waiting for split cleanup; finish it before requesting another close.",
                ));
                cx.notify();
                return true;
            }
            return false;
        }
        let capture_first_source = entry.deferred_close.is_none();
        let close_focus = match &intent {
            WorkspaceDeferredCloseIntent::Pane { tab_id, pane_id } if capture_first_source => self
                .capture_close_survivor_focus_for_pane(
                    tab_id,
                    pane_id,
                    keyboard_close_focus,
                    window,
                    cx,
                ),
            _ => None,
        };
        let close_tab_focus = match &intent {
            WorkspaceDeferredCloseIntent::Tab { tab_id } if capture_first_source => {
                tab_close_focus_override
                    .unwrap_or_else(|| self.capture_close_tab_focus_for_tab(tab_id, window, cx))
            }
            _ => None,
        };
        let Some(entry) = self.workspace_resource_operations.get_mut(&split_pane_id) else {
            return false;
        };
        let measurement_started = entry.split_measurement_started();
        match entry.defer_close_with_focus_tickets(intent, close_focus, close_tab_focus) {
            WorkspaceDeferredCloseRequest::AlreadyPending => {
                self.status = Some(crate::locale::text(
                    "已有一个关闭操作正在等待分屏清理；请先完成该操作。",
                    "A close request is already waiting for split cleanup; finish that request first.",
                ));
                cx.notify();
            }
            WorkspaceDeferredCloseRequest::Duplicate => {}
            WorkspaceDeferredCloseRequest::Stored if measurement_started => {
                self.cancel_workspace_restore(&split_pane_id);
                if self.failed_split_candidate_without_resources(&split_pane_id) {
                    // open 任务已失败结束，不会再有资源清理回执；立即收尾并回放原关闭意图，
                    // 否则 deferred_close 会永久等待一个不存在的 ACK。
                    self.finalize_cancelled_workspace_split_after_cleanup(
                        &split_tab_id,
                        &split_pane_id,
                        &operation_id,
                        window,
                        cx,
                    );
                } else if self.failed_split_pending_matches(
                    &operation_id,
                    &split_tab_id,
                    &split_pane_id,
                ) {
                    // Ready 收尾失败仍可能保留 session/orphan；改走 ClosePane，不能等待
                    // 一个已经结束的创建任务回执。仍有在途资源但未写回失败时继续等待。
                    if !self.abandon_failed_split_with_resources(
                        &split_tab_id,
                        &split_pane_id,
                        &operation_id,
                        cx,
                    ) {
                        self.status = Some(crate::locale::text(
                            "分屏资源归属或关闭状态未能核对；保留原记录，请稍后重试关闭。",
                            "Split resource ownership or close state could not be verified; the record was retained. Retry close shortly.",
                        ));
                        self.refresh_workspace_views(cx);
                        cx.notify();
                    }
                } else {
                    self.status = Some(crate::locale::text(
                        "正在取消分屏创建；收到资源清理回执后继续关闭。",
                        "Cancelling split creation; close will continue after its cleanup receipt.",
                    ));
                    self.refresh_workspace_views(cx);
                    cx.notify();
                }
            }
            WorkspaceDeferredCloseRequest::Stored => {
                // 尚未进入测量门，因此没有 open task 持有资源或可能返回迟到 ACK。
                self.cancel_workspace_restore(&split_pane_id);
                self.finalize_cancelled_workspace_split_after_cleanup(
                    &split_tab_id,
                    &split_pane_id,
                    &operation_id,
                    window,
                    cx,
                );
            }
        }
        true
    }

    /// 仅退役身份精确且无 session/orphan owner 的已取消候选，再单次重放原关闭意图与焦点票据。
    ///
    /// @author kongweiguang
    fn finalize_cancelled_workspace_split_after_cleanup(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        operation_id: &str,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        let pending_matches = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation())
            .is_some_and(|operation| {
                matches!(
                    operation,
                    WorkspaceResourceOperation::CreatePane {
                        operation_id: pending_id,
                        tab_id: pending_tab,
                        pane,
                        ..
                    } if pending_id.as_str() == operation_id
                        && pending_tab == tab_id
                        && pane.id == *pane_id
                )
            });
        let Some(entry) = self.workspace_resource_operations.get(pane_id) else {
            return;
        };
        if !pending_matches || entry.operation_id() != operation_id || !entry.cancel_requested() {
            return;
        }
        if !self.workspace_runtime.has_no_session_or_orphan(pane_id) {
            self.status = Some(crate::locale::text(
                "分屏资源仍待清理；原关闭操作会在核对完成后继续。",
                "Split resources still need cleanup; the original close will continue after confirmation.",
            ));
            cx.notify();
            return;
        }
        if self.workspace_runtime.pane(pane_id).is_some()
            && !matches!(self.workspace_runtime.remove_empty_pane(pane_id), Ok(true))
        {
            self.status = Some(crate::locale::text(
                "分屏取消已收到回执，但空 pane 尚未能安全移除。",
                "Split cancellation was acknowledged, but its empty pane could not be safely removed.",
            ));
            cx.notify();
            return;
        }
        if !self
            .workspace_controller
            .as_mut()
            .is_some_and(|controller| controller.discard_pending_resource_operation())
        {
            self.status = Some(crate::locale::text(
                "分屏取消回执与当前 controller 操作不匹配；资源记录仍保留。",
                "The split cancellation receipt did not match the current controller operation; its record was retained.",
            ));
            cx.notify();
            return;
        }
        let deferred_close = self
            .workspace_resource_operations
            .get_mut(pane_id)
            .and_then(|entry| {
                entry.take_deferred_close_after_cleanup_with_focus(operation_id, true)
            });
        self.workspace_resource_operations.remove(pane_id);
        if self
            .status
            .as_ref()
            .is_some_and(|status| is_split_creation_status(status.as_ref()))
        {
            self.status = None;
        }
        self.refresh_workspace_views(cx);
        if let Some((intent, close_focus, close_tab_focus)) = deferred_close {
            self.replay_deferred_workspace_close(intent, close_focus, close_tab_focus, window, cx);
        }
        cx.notify();
    }

    /// Tab/批量与最后一个 pane 仍走原保护入口；回放直接携带首个请求的票据，禁止 ACK 时重新捕获焦点。
    ///
    /// @author kongweiguang
    fn replay_deferred_workspace_close(
        &mut self,
        intent: WorkspaceDeferredCloseIntent,
        close_focus: Option<CloseSurvivorFocusIntent>,
        close_tab_focus: Option<CloseTabFocusIntent>,
        window: &mut Window,
        cx: &mut Context<RootView>,
    ) {
        match intent {
            WorkspaceDeferredCloseIntent::Pane { tab_id, pane_id } => {
                let layout = self.workspace_controller.as_ref().and_then(|controller| {
                    controller
                        .snapshot()
                        .terminal_tabs
                        .iter()
                        .find(|tab| tab.id() == &tab_id)
                        .and_then(WorkspaceSessionTab::terminal_layout)
                });
                if !is_last_committed_workspace_pane(layout, &pane_id) {
                    if is_removed_uncommitted_workspace_pane(
                        layout,
                        self.workspace_runtime.pane(&pane_id).is_some(),
                        &pane_id,
                    ) {
                        // 精确 split 取消 ACK 已移除此 preview；只消费先前来源，不能在此按当前焦点重新捕获。
                        self.complete_close_survivor_focus(close_focus, cx);
                        return;
                    }
                    let result = self.workspace_controller.as_mut().map(|controller| {
                        controller.apply_pane_event(
                            &tab_id,
                            crate::features::workspace_panes::WorkspacePaneEvent::Close(pane_id),
                        )
                    });
                    match result {
                        Some(Ok(WorkspaceControllerEffect::ResourceOperation(operation))) => {
                            self.handle_workspace_resource_operation_with_focus(
                                operation,
                                close_focus,
                                None,
                                cx,
                            );
                        }
                        Some(Err(error)) => {
                            self.status = Some(error.public_message().to_owned().into());
                            cx.notify();
                        }
                        _ => {}
                    }
                    return;
                }
                self.handle_workspace_render_event(
                    super::workspace_render::WorkspaceRenderEvent::Pane {
                        tab_id,
                        event: crate::features::workspace_panes::WorkspacePaneEvent::Close(pane_id),
                    },
                    window,
                    cx,
                );
            }
            WorkspaceDeferredCloseIntent::Tab { tab_id } => {
                let result = self
                    .workspace_controller
                    .as_mut()
                    .map(|controller| controller.apply_tab_event(WorkspaceTabEvent::Close(tab_id)));
                match result {
                    Some(Ok(WorkspaceControllerEffect::ResourceOperation(operation))) => {
                        self.handle_workspace_resource_operation_with_focus(
                            operation,
                            None,
                            close_tab_focus,
                            cx,
                        );
                    }
                    Some(Ok(WorkspaceControllerEffect::Changed { .. })) => {
                        self.refresh_workspace_views(cx);
                        self.persist_workspace_snapshot(cx);
                    }
                    Some(Ok(WorkspaceControllerEffect::Unchanged)) => {}
                    Some(Err(error)) => {
                        self.status = Some(error.public_message().to_owned().into());
                        cx.notify();
                    }
                    None => {}
                }
            }
            WorkspaceDeferredCloseIntent::Batch(intent) => {
                self.handle_workspace_tab_event(&WorkspaceTabEvent::CloseBatch(intent), window, cx);
            }
        }
    }

    /// 将精确取消回执排入窗口下一轮更新；身份复核与 entry 移除共同保证重复回调不重放。
    ///
    /// @author kongweiguang
    pub(super) fn schedule_cancelled_workspace_split_finalize(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        operation_id: &str,
        cx: &mut Context<RootView>,
    ) {
        let matches = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation())
            .is_some_and(|operation| {
                matches!(
                    operation,
                    WorkspaceResourceOperation::CreatePane {
                        operation_id: pending_id,
                        tab_id: pending_tab,
                        pane,
                        ..
                    } if pending_id.as_str() == operation_id
                        && pending_tab == tab_id
                        && pane.id == *pane_id
                )
            });
        let Some(entry) = self.workspace_resource_operations.get(pane_id) else {
            return;
        };
        if !matches || entry.operation_id() != operation_id || !entry.cancel_requested() {
            return;
        }
        if !self.workspace_runtime.has_no_session_or_orphan(pane_id) {
            return;
        }
        let window_handle = self.window_handle;
        let tab_id = tab_id.clone();
        let pane_id = pane_id.clone();
        let operation_id = operation_id.to_owned();
        cx.spawn(async move |this, cx| {
            let _ = cx.update_window(window_handle, move |_, window, app| {
                let _ = this.update(app, |root, cx| {
                    root.finalize_cancelled_workspace_split_after_cleanup(
                        &tab_id,
                        &pane_id,
                        &operation_id,
                        window,
                        cx,
                    );
                });
            });
        })
        .detach();
    }

    /// 所有恢复任务都返回后才续跑被取消的关闭；仍有 orphan 时保留操作供用户重试清理。
    pub(super) fn complete_pending_workspace_close_after_restore_ack(
        &mut self,
        pane_id: &PaneId,
        cx: &mut Context<RootView>,
    ) {
        let operation = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation())
            .filter(|operation| match operation {
                WorkspaceResourceOperation::ClosePane {
                    pane_id: closing, ..
                } => closing == pane_id,
                WorkspaceResourceOperation::CloseTab { pane_ids, .. } => pane_ids.contains(pane_id),
                WorkspaceResourceOperation::CreatePane { .. } => false,
            })
            .cloned();
        let Some(operation) = operation else {
            return;
        };
        let pane_ids = match &operation {
            WorkspaceResourceOperation::ClosePane { pane_id, .. } => vec![pane_id.clone()],
            WorkspaceResourceOperation::CloseTab { pane_ids, .. } => pane_ids.clone(),
            WorkspaceResourceOperation::CreatePane { .. } => return,
        };
        if let Some(pane) = self.workspace_runtime.pane(pane_id)
            && pane.phase == RuntimePanePhase::RestorePending
            && pane.session_id.is_none()
        {
            let marked = self.workspace_runtime.mark_restore_failed(pane_id);
            let status_set = self.workspace_runtime.set_status(
                pane_id,
                Some(crate::locale::text(
                    "启动已取消，可以安全关闭此 pane。",
                    "Startup was cancelled; this pane can now be closed safely.",
                )),
            );
            if marked.is_err() || status_set.is_err() {
                self.complete_workspace_resource_failure(
                    operation.operation_id(),
                    crate::locale::text(
                        "启动取消已收到回执，但 pane 状态更新失败；工作区关闭保持未提交。",
                        "Startup cancellation was acknowledged, but pane state could not be updated; workspace close remains uncommitted.",
                    ),
                    cx,
                );
                return;
            }
        }
        if pane_ids.iter().any(|id| {
            self.workspace_runtime
                .pane(id)
                .is_some_and(|pane| pane.phase == RuntimePanePhase::RestorePending)
        }) {
            return;
        }
        let orphan_pending = match &operation {
            WorkspaceResourceOperation::ClosePane { pane_id, .. } => self
                .workspace_runtime
                .orphan_cleanup_for_pane(pane_id)
                .next()
                .is_some(),
            WorkspaceResourceOperation::CloseTab { tab_id, .. } => self
                .workspace_runtime
                .orphan_cleanup_for_tab(tab_id)
                .next()
                .is_some(),
            WorkspaceResourceOperation::CreatePane { .. } => false,
        };
        if orphan_pending {
            self.complete_workspace_resource_failure(
                operation.operation_id(),
                crate::locale::text(
                    "已创建的终端仍待清理；重试关闭可继续清理，不会重新创建会话。",
                    "A created terminal still needs cleanup. Retry close to continue cleanup; no new session will be created.",
                ),
                cx,
            );
            return;
        }
        self.handle_workspace_resource_operation(operation, cx);
    }

    /// 可见页面与 controller 的后台选择分别校验，避免共享工作台或中心工具页被后台文件关闭抢占。
    ///
    /// @author kongweiguang
    pub(super) fn nonterminal_workspace_tab_is_visible(&self, tab_id: &TabId) -> bool {
        let Some(controller) = self.workspace_controller.as_ref() else {
            return false;
        };
        let snapshot = controller.snapshot();
        if snapshot.active_tab_id.as_ref() != Some(tab_id) {
            return false;
        }
        snapshot.terminal_tabs.iter().any(|tab| {
            tab.id() == tab_id
                && match tab {
                    WorkspaceSessionTab::WorkspaceFile { .. }
                    | WorkspaceSessionTab::FileWorkspace { .. } => {
                        self.center_panel == CenterPanel::Editor
                    }
                    WorkspaceSessionTab::SftpTransfer { .. } => {
                        self.center_panel == CenterPanel::Files
                            && self.files_workspace_selection
                                == super::workspace_files::FilesWorkspaceSelection::TransferTab(
                                    tab_id.clone(),
                                )
                    }
                    WorkspaceSessionTab::Extension { .. } => {
                        self.center_panel == CenterPanel::Contributed
                            && self.active_content_scope.as_ref()
                                == Some(&crate::plugins::content::ContentScope::Tab(tab_id.clone()))
                    }
                    _ => false,
                }
        })
    }

    /// 非终端标签经 editor guard 后提交关闭，再释放独立实体；后继页面读取 reducer 的最新选择。
    /// 无窗口回调只延后一轮同步，导航代次变化时让位于用户较新的选择。
    /// 扩展实例只有在资源关闭和 controller 提交都成功后才能移除。
    ///
    /// @author kongweiguang
    pub(super) fn complete_nonterminal_workspace_tab_close(
        &mut self,
        operation_id: String,
        tab_id: TabId,
        cx: &mut Context<RootView>,
    ) {
        let was_active = self.nonterminal_workspace_tab_is_visible(&tab_id);
        let navigation_generation = self.surface_navigation_generation;
        let result = self
            .workspace_controller
            .as_mut()
            .map(|controller| controller.complete_resource_operation(&operation_id, Ok(())));
        match result {
            Some(Ok(_)) => {
                let scope = crate::plugins::content::ContentScope::Tab(tab_id.clone());
                self.content_failures.remove(&scope);
                if self.content_host.phase(&scope)
                    == Some(crate::plugins::content::ContentPhase::Closed)
                    && let Err(error) = self.content_host.finalize_close(&scope)
                {
                    self.status = Some(error.public_message().to_owned().into());
                    cx.notify();
                    return;
                }
                self.cancel_file_sftp_selections_for_tab(&tab_id, cx);
                self.remove_workspace_file_tab_after_close(&tab_id);
                self.update_runtime_layout_after_close(&tab_id, true);
                self.note_close_batch_tab_success(&tab_id);
                self.status = None;
                self.refresh_workspace_views(cx);
                self.persist_workspace_snapshot(cx);
                self.advance_workspace_tab_close_batch(cx);
                self.maybe_close_empty_secondary(cx);
                if was_active {
                    let window_handle = self.window_handle;
                    cx.spawn(async move |this, cx| {
                        let _ = cx.update_window(window_handle, move |_, window, app| {
                            let _ = this.update(app, |root, cx| {
                                if !root.host_shutdown_requested
                                    && root.pending_quit_intent.is_none()
                                    && root.surface_navigation_generation == navigation_generation
                                {
                                    root.activate_current_workspace_surface_after_close(window, cx);
                                }
                            });
                        });
                    })
                    .detach();
                }
            }
            Some(Err(error)) => self.status = Some(error.public_message().into()),
            None => return,
        }
        cx.notify();
    }

    /// 资源关闭失败时保留 controller 的失败候选，供用户显式重试。
    pub(super) fn complete_workspace_resource_failure(
        &mut self,
        operation_id: &str,
        message: SharedString,
        cx: &mut Context<RootView>,
    ) {
        if let Some(WorkspaceResourceOperation::CloseTab {
            operation_id: current,
            tab_id,
            ..
        }) = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_resource_operation())
            && current == operation_id
        {
            self.plugin_tab_close_deadlines.remove(tab_id);
        }
        let completion_error = self.workspace_controller.as_mut().and_then(|controller| {
            controller
                .complete_resource_operation(
                    operation_id,
                    Err(WorkspaceRestoreFailure::ResourceFailure),
                )
                .err()
        });
        let mut visible_message = match completion_error {
            Some(error) => SharedString::from(format!("{} {}", message, error.public_message())),
            None => message,
        };
        if let Some(remaining) = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_close_batch_remaining_count())
        {
            visible_message = SharedString::from(format!(
                "{visible_message}{}",
                crate::locale::text(
                    format!(
                        " 批量关闭已停止，仍有 {remaining} 个目标保留；再次执行同一关闭操作可重试剩余目标。"
                    ),
                    format!(
                        " Batch close stopped with {remaining} targets retained; run the same close action again to retry the remaining targets."
                    ),
                )
            ));
        }
        self.status = Some(visible_message);
        self.refresh_workspace_views(cx);
        cx.notify();
    }

    /// 仅在当前 tab 获得成功资源 ACK 后启动固定快照中的下一项；直接派发避免弱实体回投丢失关闭意图。
    /// 批次成功后才异步请求移除临时 SFTP 工作台，失败回执不会改变当前视图。
    ///
    /// @author kongweiguang
    fn advance_workspace_tab_close_batch(&mut self, cx: &mut Context<RootView>) {
        let batch_was_pending = self
            .workspace_controller
            .as_ref()
            .and_then(|controller| controller.pending_close_batch_remaining_count())
            .is_some();
        let result = self
            .workspace_controller
            .as_mut()
            .map(|controller| controller.advance_close_batch());
        match result {
            Some(Ok(Some(operation))) => {
                self.handle_workspace_resource_operation(operation, cx);
            }
            Some(Ok(None)) => {
                self.close_shared_sftp_workbench_after_successful_batch(cx);
                self.close_preferences_tab_after_successful_batch(cx);
                let batch_finished = batch_was_pending
                    && self
                        .workspace_controller
                        .as_ref()
                        .and_then(|controller| controller.pending_close_batch_remaining_count())
                        .is_none();
                if batch_finished && let Some(pending) = self.pending_close_batch_focus.as_mut() {
                    let intent = pending.intent.clone();
                    let focus = pending.take_after_successful_batch(&intent);
                    self.pending_close_batch_focus = None;
                    if let Some(focus) = focus {
                        self.complete_close_tab_focus(focus, cx);
                    }
                }
            }
            None => {}
            Some(Err(error)) => {
                self.status = Some(error.public_message().to_owned().into());
                self.refresh_workspace_views(cx);
            }
        }
    }

    /// 批量关闭只保留首个有效焦点快照，重试不得用当前菜单/标签焦点替换它。
    ///
    /// @author kongweiguang
    fn retain_close_batch_focus(
        &mut self,
        ticket: PendingCloseBatchFocus,
        may_replace_previous: bool,
    ) {
        if self
            .pending_close_batch_focus
            .as_ref()
            .is_some_and(|pending| pending.matches_intent(&ticket.intent))
        {
            return;
        }
        if !may_replace_previous {
            return;
        }
        let deferred_close_conflict = self.workspace_resource_operations.values().any(|entry| {
            entry.deferred_close.as_ref().is_some_and(|intent| {
                intent != &WorkspaceDeferredCloseIntent::Batch(ticket.intent.clone())
            })
        });
        if deferred_close_conflict {
            return;
        }
        self.pending_close_batch_focus = Some(ticket);
    }

    /// 只有成功提交 CloseTab 的资源 ACK 才能标记批次中的焦点目标已真正移除。
    ///
    /// @author kongweiguang
    fn note_close_batch_tab_success(&mut self, tab_id: &TabId) {
        if let Some(pending) = self.pending_close_batch_focus.as_mut() {
            pending.note_tab_closed(tab_id);
        }
    }

    /// 关闭提交后按 reducer 的真实布局同步运行态 pane 布局索引，并释放已完成回收的标签工具。
    fn update_runtime_layout_after_close(&mut self, tab_id: &TabId, remove_tab: bool) {
        if remove_tab {
            self.finalize_plugin_tab_tools(tab_id);
            self.workspace_runtime.remove_tab_layout(tab_id);
            return;
        }
        let layout = self.workspace_controller.as_ref().and_then(|controller| {
            controller
                .snapshot()
                .terminal_tabs
                .iter()
                .find_map(|tab| match tab {
                    kerminal_application::workspace::WorkspaceSessionTab::Terminal {
                        id,
                        layout,
                        ..
                    } if id == tab_id => Some(layout.clone()),
                    _ => None,
                })
        });
        if let Some(layout) = layout {
            self.workspace_runtime
                .register_tab_layout(tab_id.clone(), layout);
        } else {
            self.workspace_runtime.remove_tab_layout(tab_id);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_workspace_close.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/workspace_close_transfer_guard.rs"]
mod transfer_close_guard_tests;

/// 只撤销同一文件的 CloseTab 候选；迟到取消不得释放其它资源操作的所有权。
///
/// @author kongweiguang
fn cancel_unclosed_file_tab_operation(
    controller: &mut WorkspaceController,
    operation_id: &str,
    tab_id: &TabId,
) -> bool {
    if !matches!(controller.pending_resource_operation(),
        Some(WorkspaceResourceOperation::CloseTab { operation_id: current, tab, .. })
            if current == operation_id && tab.id() == tab_id
                && matches!(tab.as_ref(), WorkspaceSessionTab::WorkspaceFile { .. } | WorkspaceSessionTab::FileWorkspace { .. }))
    {
        return false;
    }
    controller.discard_pending_resource_operation()
}

#[cfg(test)]
#[path = "../../tests/unit/root_workspace_file_close_cancel.rs"]
mod file_close_cancel_tests;

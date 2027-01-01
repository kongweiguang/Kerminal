//! The workspace tags are coordinated with the actual resources. Reducer candidates are only submitted after the resource acknowledgment is received.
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

/// The resource descriptor retains the persistent identity of the pane/tab. The source of the queue is verified separately from the descriptor.
#[derive(Clone, Debug, PartialEq)]
struct TransferCloseTarget {
    origin: TransferOrigin,
    descriptor: TransferCloseDescriptor,
}

/// The source of the terminal is uniquely determined by PaneId. However, it still carries the parent Tab descriptor to ensure that the pane is not replaced by another layout.
#[derive(Clone, Debug, PartialEq)]
enum TransferCloseDescriptor {
    Tab(WorkspaceSessionTab),
    Pane {
        tab: WorkspaceSessionTab,
        pane_id: PaneId,
    },
}

/// After asynchronous verification, the process continues with the original user events or controller resources. Optional large-scale focus boxes can be used to avoid overcrowding regular events.
#[derive(Clone, Debug)]
enum PendingTransferCloseAction {
    WorkspaceEvent(WorkspaceTabEvent),
    ResourceOperation {
        operation: WorkspaceResourceOperation,
        close_focus: Option<Box<CloseSurvivorFocusIntent>>,
        close_tab_focus: Option<CloseTabFocusIntent>,
    },
}

/// Before confirming the closure, all pending queries will be frozen. Delayed queries cannot be applied to the newly replaced pane/tab.
#[derive(Clone, Debug)]
pub(super) struct PendingTransferCloseGuard {
    generation: u64,
    action: PendingTransferCloseAction,
    targets: Vec<TransferCloseTarget>,
}

impl PendingTransferCloseGuard {
    /// Close requests and verify the snapshot based on the source and complete descriptor information. Retain late receipts when tags are replaced or requests are updated.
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

    /// The generation and the complete, persistent identity of each source must match simultaneously; moreover, the pane must still belong to the original layout.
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

/// The mapping of each persistent file source within the target to the stable TransferOrigin will be disabled. Temporary workstations will not access the workspace snapshots.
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

/// Batches collect data from TerminalPane, SFTP, and WorkspaceFile based on the target sets captured during the click operation.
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

/// Independent resource operations also use the same gate, covering both individual panes and non-batch CloseTab operations with direct feedback mechanisms.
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

/// Keep the order of source files intact, and read each application owner one by one. The shared cancellation token is used throughout the entire batch of pre-checks.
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

/// The gate will not be established or closed when there is no exit path, lack of transmission services, or no reliable source from which to obtain information.
///
/// @author kongweiguang
fn should_start_transfer_close_guard(
    host_shutdown_requested: bool,
    transfer_service_available: bool,
    target_count: usize,
) -> bool {
    !host_shutdown_requested && transfer_service_available && target_count > 0
}

/// Convert a set of application query results into a unique decision for closing the transaction. Any query errors or any blockers must be addressed before proceeding with the transaction.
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

/// Only when there are zero blockers can the batch be applied. Any errors will be recorded as security errors.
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

/// Only when “Activate” is accepted by the reducer, does the Root become visible to the pane. Rejections, unavailability, and resource operations must close the navigation gate.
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

/// When creating a split pane that occupies a unique resource slot of the reducer, it is necessary to retain the original closed target to prevent concurrent events from overriding user intentions.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum WorkspaceDeferredCloseIntent {
    Pane { tab_id: TabId, pane_id: PaneId },
    Tab { tab_id: TabId },
    Batch(WorkspaceCloseBatchIntent),
}

/// Duplicate events remain idempotent; later targets cannot replace the first saved closure intention.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WorkspaceDeferredCloseRequest {
    Stored,
    Duplicate,
    AlreadyPending,
}

impl WorkspaceDeferredCloseIntent {
    /// Only associate the cancellation of the creation source, candidate pane, or the tab it belongs to with the split, to avoid accidentally canceling operations in other workspaces.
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

/// Only when the target is indeed the only pane in the submitted layout can you close the tab to
/// confirm the gate closure. The candidate split pane has not been submitted to this tree yet, so
/// it cannot be mistakenly identified as the last original pane due to its number of panes.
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

/// When the intention to replay is canceled, the cancelled candidate pane is removed from the runtime; this precise stale close is considered to have been satisfied.
///
/// @author kongweiguang
pub(super) fn is_removed_uncommitted_workspace_pane(
    layout: Option<&TerminalLayoutNode>,
    runtime_has_pane: bool,
    pane_id: &PaneId,
) -> bool {
    !runtime_has_pane && !layout.is_some_and(|layout| layout.contains_pane(pane_id))
}

/// The transition text for creating/canceling split pane operations no longer corresponds to any
/// actionable objects after they are retired or automatically discarded. It is better to handle
/// this issue through centralized decision-making to avoid having separate lists in both Chinese
/// and English for the cleanup logic.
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

/// Merge the admission, cancel, and close focus intentions into the existing pane→operation mapping item. No additional queues or state machines are required.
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
    /// The new reducer operation starts without any measurements, cancellations, or focusable tickets, thereby avoiding inheriting the cleanup state of the previous generation of panes.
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

    /// When the split pane fails to transfer to ClosePane, it inherits the original closing
    /// intention and focus ticket. Only after the real resource is successfully closed will the
    /// ticket be handed over. If the closure fails, the same entry will still retain the retry
    /// entrance. During this period, cancel_requested prevents re-admission.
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

    /// It exposes the identity of the operator, enabling precise matching between the controller and the asynchronous notifications.
    ///
    /// @author kongweiguang
    pub(super) fn operation_id(&self) -> &str {
        &self.operation_id
    }

    /// Determine whether there is already a real layout measurement admission before the task
    /// completion, to decide whether to remove the placeholder or wait for resource acknowledgment.
    /// Blank candidates that have been measured but failed to complete the task will no longer wait
    /// for acknowledgments.
    ///
    /// @author kongweiguang
    pub(super) fn split_measurement_started(&self) -> bool {
        self.split_measured_layout_generation.is_some()
    }

    /// Only precise and uncanceled operation records are allowed for one-time measurement admission. Late events cannot revive canceled splits.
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

    /// It only resets the measurement markers for the same failed operation; the caller must ensure that there are no sessions,orphans, or cancellation intentions.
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

    /// Close the measurement gates in the same entry, and keep the first target as closed. This helps prevent a bifurcation between the second map and the main state.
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

    /// The pane and tab focus documents are saved together when the same split owner receives notifications for the first time after a task is closed. Repeated requests will not result in an upgraded version of the document.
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

    /// When closing a pane at the tag level, the Tab intention is associated with the first
    /// focusable item in that pane. If there are other intentions already in place (such as
    /// previous attempts to close split panes), the original intentions remain intact, but retries
    /// are still allowed. The user's original goal cannot be overridden.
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
            // The original closing intention is still prioritized; this time, the tag only responsible for retrying the same ClosePane operation. If it succeeds, the original intention will be followed again.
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

    /// When canceling a previous Close operation, only the same pane→entry is borrowed. The first source entry remains unchanged; the cancelation, resource ACK, and measurement states remain unaffected.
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

    /// During the restoration wait period, the terminal tab will have a separate navigation panel, ensuring that it doesn’t overlap with the focus of the remaining panels.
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

    /// Expose the canceled facts without transferring their ownership, to avoid requiring additional maintenance for an independent cancellation table in the UI.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_requested(&self) -> bool {
        self.cancel_requested
    }

    /// Achieve the original goal of deferred closure in one go, while also managing two types of independent focusable documents. This helps prevent re-capturing of newer user focuses during ACK playback processes.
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

/// Only those admissions that have been confirmed can wait for resource acknowledgments.
/// Placeholders that are not displayed and have never been admitted do not have any pending tasks.
/// Canceled admissions are still considered in progress, and it cannot be inferred from the token
/// being no longer current that the resources have been cleaned up.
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

/// The cancel operation affects only those recovery intentions that have not yet been admitted, and
/// does not affect the forged resource ACK. Both existing projections must become retryable
/// failures simultaneously. If the real close operation fails due to mixed tags, this placeholder
/// will not wait indefinitely for a task that no longer exists, as a result of the cancel flag.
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

/// The async close notification may be delayed. It contains the original resource information, but the owner cannot be determined from the deprecated Panes.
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

/// It only carries the user's focus intent and complete surviving binding before this closure. The old focus handle is used only for verification purposes, and does not extend the session lifecycle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CloseSurvivorFocusIntent {
    focus: PendingPaneFocusIntent,
    binding: UiSessionBinding,
}

/// The active terminal tab is disabled, retaining only the navigation/focus generation and comparable handles. It does not hold ownership of sessions or reconnections.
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

/// The snapshot in front of the confirmation box will be saved according to the requested generation; `None` also indicates that it has been captured but does not qualify for transfer.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingCloseTabConfirmationFocus {
    request_id: u64,
    tab_id: TabId,
    focus: Option<CloseTabFocusIntent>,
    confirmed: bool,
}

/// The focus snapshot used for batch disabling is only valid for the original fixed target set and the requesting generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingCloseBatchConfirmationFocus {
    request_id: u64,
    intent: WorkspaceCloseBatchIntent,
    target_tab_id: Option<TabId>,
    focus: Option<CloseTabFocusIntent>,
    confirmed: bool,
}

impl PendingCloseBatchConfirmationFocus {
    /// Even if the request is not processed with a valid terminal focus, the request identity will still be retained. This helps prevent the creation of new invoices during ACK or retry operations, based on the new focus.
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

    /// Only pop-up receipts from the same generation and with the same intent can change the request status.
    ///
    /// @author kongweiguang
    pub(super) fn confirm(&mut self, request_id: u64, intent: &WorkspaceCloseBatchIntent) -> bool {
        if self.request_id != request_id || self.intent != *intent {
            return false;
        }
        self.confirmed = true;
        true
    }

    /// Canceling only revokes the current precise request. Late cancellations will not affect the updated batches.
    ///
    /// @author kongweiguang
    pub(super) fn cancel(&self, request_id: u64, intent: &WorkspaceCloseBatchIntent) -> bool {
        self.request_id == request_id && self.intent == *intent
    }

    /// Batch events only consume the confirmation ticket once. The `None` identifier remains active in case retrying is necessary due to failures.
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

/// It maintains the same focus source across all CloseTab ACK operations. Only after a complete batch of operations is successfully executed is a transfer allowed between roots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingCloseBatchFocus {
    intent: WorkspaceCloseBatchIntent,
    target_tab_id: Option<TabId>,
    focus: Option<CloseTabFocusIntent>,
    target_closed: bool,
    consumed: bool,
}

impl PendingCloseBatchFocus {
    /// After filtering out temporary workstations, if the original activity tab is no longer included in the target set, its focus status will be revoked, but its batch identity will remain intact.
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

    /// Failures and retries remain recorded from the initial source; only those successful submissions in this specific batch are recorded.
    ///
    /// @author kongweiguang
    pub(super) fn note_tab_closed(&mut self, tab_id: &TabId) {
        if self.target_tab_id.as_ref() == Some(tab_id) {
            self.target_closed = true;
        }
    }

    /// When a whole batch of ACKs is completed, the original ticket can be consumed at once. There is no need for any transfer process if the target cannot be successfully closed or if the intention changes.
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

    /// Only the source captured during the first attempt can be reused for the same failed batch. The new focus selected in the menu cannot replace the original ticket.
    ///
    /// @author kongweiguang
    fn matches_intent(&self, intent: &WorkspaceCloseBatchIntent) -> bool {
        self.intent == *intent
    }
}

impl PendingCloseTabConfirmationFocus {
    /// The newly confirmed requests have canceled or expired. The focus ticket is only valid for this stable TabId and generation.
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

    /// Only the confirmation callback for the same request can authorize the subsequent Close event to consume the pre-popover focus.
    ///
    /// @author kongweiguang
    pub(super) fn confirm(&mut self, request_id: u64, tab_id: &TabId) -> bool {
        if self.request_id != request_id || self.tab_id != *tab_id {
            return false;
        }
        self.confirmed = true;
        true
    }

    /// Cancel only removes the same confirmation request. Late cancellations cannot erase newer tickets.
    ///
    /// @author kongweiguang
    pub(super) fn cancel(&self, request_id: u64, tab_id: &TabId) -> bool {
        self.request_id == request_id && self.tab_id == *tab_id
    }

    /// “Close” only consumes those fully matched tickets that have been confirmed. The “None” option prevents the focus from being reclaimed during the modal process.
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

/// The Restore ACK only removes the original focus data of the exact Close owner; the cancel status of the split entries and other generation entries remain unchanged.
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

/// The Restore ACK only consumes the first focus ticket from the same CloseTab owner; failed, canceled, and old generation entries are not removed.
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

/// Keep the same focus behavior as the reducer after closing the panel: The focus remains unchanged unless the panel is not the current one. Never re-select a different panel during the confirmation process.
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

/// When the receipt is closed, no new target can be selected. Any change in user navigation, actual focus, generation restoration, or session owner will render the original transfer ineffective.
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

/// CloseTab ACK can only be transferred along the existing active tabs that have not yet been replaced. The focus boundary is determined based on the results of the window inspection.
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

/// The search for closing tickets only allows the original query box, the unfocused state left
/// after it is retired, the original pane, or the Root to continue the process of handing over.
/// After the node corresponding to the precise FocusHandle exits the render tree, GPUI will fall
/// back to App; this fallback applies only to the original search/pane handles within the ticket.
/// Modals, other editors, and new generations are still rejected by the ownership window and the
/// caller's navigation/focus generation window.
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

/// Close resources one by one, following the same absolute deadline. Keep track of each operation’s status separately to ensure that any failure in one process does not cause issues in subsequent processes.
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
    /// It only records the physical focus of the element whose visibility is to be disabled, or the
    /// exact control focus confirmed by the keyboard click when the disable button is pressed. The
    /// focused element remains unchanged after the reduction process. If the element is not bound
    /// to a specific panel, it will not be automatically recreated or re-bound. Additionally, the
    /// element cannot be reassigned to another neighbor during this process.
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

    /// When Split still occupies a resource slot without a Close operation, the same transfer data
    /// is captured as the original pane. ACK replay cannot call this entry. Only the precisely
    /// unsubmitted preview pane can borrow the existing candidate layout to locate the survivor.
    /// Regular closures still only rely on the already submitted layout.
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

    /// The generation of the window is only submitted after the original close operation is
    /// successful. User focus switching, modal states, or exit preparations take precedence over
    /// late acknowledgments. If the complete binding and the generation of the window remain the
    /// same, the original focus entry will be reused. No button presses are performed directly, and
    /// the gate is not closed or exited bypassing any procedures.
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

    /// The handover is only performed after the original activity’s terminal tab is closed and
    /// submitted. The navigation generation and the original focus handle are used to prevent late
    /// ACK from preempting the new target. If there are remaining terminal panes, the pane selected
    /// by the reducer will be retained. If the next active label is a file/transfer label, the
    /// unified activation entry will be reused to switch panels. When the workspace is indeed
    /// empty, only the shortcut key focus will be returned to Root, avoiding the situation where
    /// closing ACK may preempt other focuses that arise later.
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
                            // Non-terminal activity labels do not have their own separate panels. The unified interface is responsible for switching between Editor/Files modes, as well as loading corresponding documents or transferring views between different documents.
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

    /// The shortcut keys within the Root and the path where the last pane closes currently hold a
    /// variable borrow from the Root. After capturing the focus, the hook for suppressing child
    /// views is activated to prevent reentrancy of the Root during confirmation requests. At the
    /// same time, the semantics of the same close confirmation and request generation are preserved
    /// in the UI menu path.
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

    /// It is only used to confirm that the terminal tab with no active state and no real
    /// Dialog/Prompt still retains its focus source. The variable Window allows the real toolkit
    /// dialog to participate in the gate control. The search input belonging to the session that is
    /// about to be closed can carry its own handle, and ACK still needs to be managed through the
    /// navigation and the generation of focus in the gate control.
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

    /// When there is no reducer operation for Deferred CloseTab, the original focus generation is still captured based on the same window and the current active-tab. Variable Window is used for dialog gate operations.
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

    /// It only identifies the terminal search box that is currently focused and belongs to a tab
    /// that needs to be closed. The exit state binding is reserved by Root for use in historical
    /// views. The exact FocusHandle of the queried Entity is used for ACK comparison, to avoid
    /// treating the focus of other Editors as an intention to close.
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

    /// Only when the user closes the real window can they carry the focus intention; the variable
    /// window is used for real dialog gate operations. Backend ACK does not re-capture the user's
    /// intentions. Backend ACK reentrancy does not rely on the current selection to re-capture the
    /// user's intentions; it still uses the resource entry without focus parameters.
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

    /// It has been confirmed that the popover snapshot is used before the popover is transmitted when `Some(ticket)` is used; the variable Window is provided for the dialog gate. When `Some(None)` is enabled, late captures are not allowed.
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

    /// Catching, confirming, and canceling are all associated with the stable TabId and request generation. The variable Window checks the actual dialog, and the Requested process runs in parallel before the popover opens.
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

    /// The batch only captures terminals that are still active and located in fixed snapshot locations; the variable Window is used for real-time dialogs with gatekeepers.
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

    /// CloseBatch only consumes the one-time confirmation that matches the original fixed target set, preventing late popovers from reading the current active tags.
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

    /// Cancel the live input after the begin and close operations. Only retain the exact view
    /// binding that was frozen during natural exits, to restore the read-only history for failed
    /// ACKs. Do not send any blur notifications to sessions that are about to be retired, nor
    /// release the session cleanup owner.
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

    /// When closing multiple panels at once, ensure that all targets are checked first. This prevents any partially closed panels from causing loss of acknowledgments for those panels that have already been processed.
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

    /// Only during batch shutdown in the workspace will all persistent transmission sources be pre-checked; the normal exit path does not pass through this entry.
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

    /// ClosePane/CloseTab reuses the same source ticket; only applies to asynchronous operations. The focus remains locked to that ticket, and the original ownership is still retained.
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

    /// The same gate covers both window events and direct resource operations. When the service is unavailable, it will be closed along the original process. If there are query errors related to already installed services, the closing process will fail.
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

    /// The acceptance barrier is checked based on the source of the frozen batch. Panel switching does not cause the pending submissions to lose their gate status; only the unsubmitted items from the current matching sources are canceled.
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

    /// For asynchronous results, first verify the request generation and the complete target descriptor. Before returning the response, unpack the original focus ticket without reconstructing the current selection intent.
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

    /// Even when there is no Window in the resource entry, the precise source queue is still refreshed. The window event additionally activates the corresponding workspace and SFTP tools.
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

    /// The system does not trigger the toggle function when the SFTP tool is already open. This prevents blocking of feedback, and also avoids hiding the queue.
    ///
    /// @author kongweiguang
    fn reveal_sftp_tool_if_needed(&mut self, window: &mut Window, cx: &mut Context<RootView>) {
        let tool = kerminal_application::preferences::ToolRailToolId::Sftp;
        if self.tool_rail_state.attached_tool() != Some(tool) {
            self.activate_tool_rail_panel_from_shortcut(tool, window, cx);
        }
    }

    /// When resource operations are already occupied by the controller, the blocked acknowledgments must be released so that failures can be retried. The resources cannot remain in a pending state without proper handling.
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

    /// The Root only takes over the temporary Tab of the shared workspace. The persistent tags and
    /// resources are still updated and closed by the controller. The return value only indicates
    /// that the Activate has been accepted: The persistent tags must receive a Changed/Unchanged
    /// status from the reducer, and the temporary workspace must remain valid. All other paths will
    /// reject the Root navigation. The CloseTab only captures the focus of the original active tab
    /// at the window entrance. The background ACK does not attempt to re-create the intended active
    /// tab.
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
        // Completed failed candidates that no longer represent real resources should not block
        // other processes or operations. The failed items remain visible, and users can explicitly
        // decide whether to discard them or keep them.
        if !matches!(event, WorkspaceTabEvent::Activate(_)) {
            self.discard_unresourced_failed_split_candidate(cx);
        }
        self.apply_workspace_tab_event(event, window, cx)
    }

    /// After confirming that there are no pending tasks through the closure of the source gate receipt, the freeze event can be applied directly to prevent further triggering of asynchronous pre-checks.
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
                // After a batch of retries, the system immediately enters a state of waiting for acknowledgments. Retry/Keep options cannot be used to continue displaying notifications even after the transactions have been closed during transit.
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
                // If ClosePane fails, it will only attempt to close the specified pane. To close a
                // tab-level component, it is necessary to save the current state of the tab first.
                // After successful execution, the system will use the existing replay mechanism to
                // close any remaining panes and remove the corresponding tabs.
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
                // After the retry distribution is completed, the failed tags will be cleared. In this state, neither Retry nor Keep mechanisms will be used anymore.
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
            // Only after the persistent tag switching operations are successfully submitted, will the temporary views associated with the closed batches be removed.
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

    /// Closing only removes the shared workbench view and advances the navigation generation. The current transfer is still held by FilesPane, so no tasks are interrupted.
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

    /// The batch deletion of temporary tags will be postponed until all persistent targets have been successfully submitted. This ensures that any failure reports won’t be lost, thereby avoiding issues in the current workflow.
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

    /// When closing the gate in batches while setting tags, wait until all persistent targets are successfully submitted before closing the gate and storing the settings (retaining the dirty draft confirmation).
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

    /// Split pane creation uses a unique open ACK. When disabled, it waits for resource
    /// acknowledgments from the file gate or sharing deadlines before submission. The controller is
    /// the sole source of tag status information. The orphan acknowledgment is independent of the
    /// layout operation generation and shares a unique resource retirement entry with the cleanup
    /// panel.
    ///
    /// @author kongweiguang
    pub(super) fn handle_workspace_resource_operation(
        &mut self,
        operation: WorkspaceResourceOperation,
        cx: &mut Context<RootView>,
    ) {
        self.handle_workspace_resource_operation_with_focus(operation, None, None, cx);
    }

    /// Two types of focus tickets are held together with a single resource task. When waiting to
    /// restore the ACK, the same entry is borrowed. Only when the original operation is
    /// successfully submitted can it be transferred to another owner. If it fails or is not
    /// cleared, it will continue to be retained by the original owner. The old acknowledgment
    /// cannot be reclaimed from the current selection.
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

    /// The cleanup of the draft files that can be canceled should be completed first, then the
    /// irreversible tools and content resources can be closed. The extended tags should be returned
    /// to their original owners for cleanup; it is important not to misuse the empty resource paths
    /// associated with file tags.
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
            // Only ClosePane can carry the “survivor handover” function. The original entry remains intact, and subsequent restoration of the ACK will no longer involve reading the current focus.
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

        // Restoring ACKs or allowing users to retry only consumes the original sources of the same Close owner; other generations/entries that are still in a split state are not deleted.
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
                    // Perform a global cleanup of the panel, or close any other instances that currently hold this SessionId. This prevents duplicate closes from occurring.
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
            // The “invisible orphan” state is only cleared during retries after the panel has been
            // cleaned. You can undo any inputs and subscriptions by closing the panel. The “visible
            // pane” state delays the undo operation until the actual close operation is successful.
            // In case of failure, or if the user decides to keep the panel active, it will still
            // remain interactive.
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
                    // The operations of the Controller may have changed, but the process of closing ACK for isolated resources still needs to be carried out according to the original rules.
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
                // The attempt to close the invisible pane failed. The issue has been reported to
                // the orphan owner, and the controller is now pending disposal. No more
                // acknowledgments can be issued using the same operation; otherwise, a message
                // indicating that the acknowledgment has expired will be displayed.
                let mut invisible_close_handed_to_orphan = false;
                for (request, result) in close_results {
                    let session_id = request.session_id;
                    match result {
                        Ok(()) => {
                            // Only after the operation is confirmed can the currently running watches,
                            // inputs, and related tools be removed. If the operation fails, these
                            // elements will still be retained, allowing users to continue interacting
                            // with the system after closing the terminal.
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
                                        // First, return to the state where attempts can be made to retry the
                                        // operation. In subsequent steps, invisible transfers and regular
                                        // Keep/Retry operations will all rely on this actual receipt as a
                                        // prerequisite. It is not possible to directly transfer the pane that is
                                        // still in the Closing state to an orphaned state.
                                        let marked = root
                                            .workspace_runtime
                                            .mark_close_failed(&pane_id, &session_id);
                                        // After a split pane fails and is converted to ClosePane, the candidate no
                                        // longer appears in any submitted layouts. If the invisible Keep/Retry
                                        // pending state is still retained, saving, creating new terminals, and
                                        // exiting will all be permanently blocked. Pass the session to the visible
                                        // orphan cleanup panel and discard the precise pending state.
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
                                        // When CloseFailed occurs, the session is still retained. Both the “Close”
                                        // button and tag-based closures will attempt to perform the same action
                                        // again. It’s important to clearly indicate the entry point in the panel
                                        // text, so users can understand why the attempt failed, while also knowing
                                        // how to retry the operation.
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
                    // The only pending request related to ClosePane has been discarded during the transfer process. Therefore, it cannot be processed using the original operation to generate a confirmation message.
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
                    // The explicit retry mechanism for the failed ClosePane is to close the tab
                    // again. The summary must point to it; otherwise, users will only be able to
                    // see the reason for the failure without knowing how to proceed with the actual
                    // resource reclaiming process.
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

    /// The file tags have been processed through the shared editor’s dirty state gate. The Entity update has no synchronization errors, and the decision to close is determined by the event results.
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

    /// When the editor is not explicitly closed, the cancel option is retained, and the
    /// document/lease remains intact. It is not possible to cancel the user’s actions, as this
    /// would result in a failure to reclaim resources for subsequent navigation. Only after
    /// confirmation of the draft can the tool be reclaimed, and the workspace can be submitted; any
    /// unknown writes remain under the editor’s own save gate.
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

    /// For the entire group, only the original host resource operations will be settled when canceling. No candidates for retaining the blocked navigation will be left.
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

    /// The placeholder still exists after the cancel, serving as a conservative indication that RestorePending is waiting for the old ACK. A bare placeholder is considered not admitted only when both records are absent.
    ///
    /// @author kongweiguang
    fn has_recorded_workspace_restore_admission(&self, pane_id: &PaneId) -> bool {
        self.workspace_restore_generations.contains_key(pane_id)
            || self.workspace_restore_cancellations.contains_key(pane_id)
    }

    /// Only the split pane that has not yet been admitted will be revoked; accurate identity verification, absence of session owners, and no orphan resources are essential for security.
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
        // When an open task fails and ends, there will be no more cleanup of the receipt. At this
        // point, users can cancel the empty candidates. Measurements or recoveries that are still
        // in progress must continue to wait for the actual ACK. Do not mistake the “Released”
        // status as a sign that the resources have been reclaimed.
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

        // When not admitted, there is no asynchronous restore of the owner. First, the generation is retired, and then the empty placeholders and reducer candidates are cleared.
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
        // After the current candidate is revoked by the user, all remaining targets in the queue will no longer be initiated, thereby avoiding any lingering processes that are still running in the background.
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

    /// Blank candidates that have been reclaimed from failed attempts will no longer generate
    /// cleanup receipts. As long as there are still sessions or orphan owners, it is necessary to
    /// wait for the actual resource receipts. Do not mistake the interface as indicating that the
    /// resources have been reclaimed.
    /// @author kongweiguang
    fn failed_split_candidate_without_resources(&self, pane_id: &PaneId) -> bool {
        self.workspace_runtime.pane(pane_id).is_some_and(|pane| {
            pane.phase == RuntimePanePhase::RestoreFailed && pane.session_id.is_none()
        }) && self.workspace_runtime.has_no_session_or_orphan(pane_id)
    }

    /// The cleanup after the “Ready” phase failed. The resource creation via CreatePane has been
    /// completed, and no further cleanup actions will be performed. Writing back to the controller
    /// failed, causing the batch queue to stop. The candidate status is now marked as
    /// “closed/tryable” instead of locked. The batch summary uses the actual reason for failure
    /// provided by the caller, rather than the old status that might still indicate “starting”. It
    /// returns whether the batch queue has indeed been stopped. This prevents subsequent cleanup
    /// actions from overwriting the batch summary.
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

    /// If the failed CreatePane operation has already been completed, and there is only a
    /// placeholder left, it will no longer block other operations with the status of "uncompleted
    /// resources". Only when the operation is precisely pending, matches an entry, and there are
    /// indeed no sessions/orphans in the running state, will it be discarded.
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
            // Candidates with the intention of closing will be cleaned up by deferred close. Those that cannot be taken away from the focus will be automatically discarded.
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
        // After the failed candidates are automatically discarded, the creation/cancelation
        // messages and batch termination summaries of the original pane no longer refer to any
        // accessible objects. Only those messages that exactly match the actual situation will be
        // cleared, to avoid erasing other operation prompts triggered by users later on.
        self.clear_discarded_split_status(failed_candidate_status.as_ref());
        self.refresh_workspace_views(cx);
        cx.notify();
        true
    }

    /// After discarding the empty candidate, the split pane summary left by that candidate is
    /// cleared. The summary of the shared batch termination is recorded separately to avoid
    /// mistakenly clearing other states based on string prefixes.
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

    /// If the split pane operation fails, after canceling the split pane, actions such as "retry
    /// restoration", pane closing, and tab closing must be performed in the same failed operation.
    /// No new closing operations are allowed. If no failure acknowledgment is received for the
    /// closing operation, it can only wait until the process is completed, to avoid duplicate
    /// closing operations.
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

    /// When attempting to close a panel using the ClosePane function, it is necessary to
    /// successfully close all remaining panels as well. First, attach the tab intentions and tab
    /// focus information to the corresponding panel’s entry. If the entry is missing, create a new
    /// one with the same operation_id. This way, even if the initial ClosePane attempt fails, the
    /// panel can still be closed again after a successful retry.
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

    /// The attempt to close the invisible pane failed. After handing over the orphan cleanup panel,
    /// the controller pending state, corresponding entries, and the focus ticket were precisely
    /// discarded. The resource gate must be released together; no permanent closing that users
    /// cannot see should remain.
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
            // The precisely closed focus tickets have become invalid due to the entry. Keeping them will only result in further closure errors in the future.
            self.pending_close_tab_confirmation_focus = None;
            self.pending_close_batch_focus = None;
        }
    }

    /// Users who have received failure notifications can now explicitly retain certain
    /// terminals/tags. Only controller pending requests, those matching the selected entry, and
    /// relevant tickets will be discarded. The actual sessions remain intact. After saving,
    /// creating new terminals, or exiting the system, the system will become available again. Users
    /// can still close the system normally at any time.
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
        // Reservations must be based on actual failure reports. Any requests that are still in the
        // “Closing” stage or remain active should not be rejected, to avoid permanently keeping the
        // panel in the “Closing” state after the failed requests have been discarded.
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
                // The snapshot is retained at the time of shutdown, but other paths may have been
                // unbound. After keeping it, the input binding will be re-established, and the
                // snapshot will be read again to avoid situations where the terminal appears to be
                // alive, but no input or refreshment can occur.
                self.restore_kept_workspace_pane_input(tab_id, &retained_pane, cx);
            }
        }
        // For tickets that have been closed due to failures, there is no longer any action
        // available regarding the temporary labels or markers associated with those tickets.
        // Continuing to retain these tickets could lead to issues in future processes, as they may
        // be reused for handling similar errors or even cause the SFTP workspace and related
        // settings to be disabled.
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

    /// The cleanup failed. The full identity of CreatePane is still being processed. The failure to
    /// complete the cleanup is treated the same as deferred close. Resources that are still in
    /// progress will not be mistakenly closed as if they had already failed.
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

    /// When there are still retained sessions/orphan resources among the failed candidates, the
    /// original CreatePane should be replaced with ClosePane. This ensures that the actual
    /// resources follow the existing CloseSession lifecycle. After successful closure, the original
    /// closure intention should be reimplemented. If any identity mismatch occurs, the original
    /// state should be preserved to avoid accidentally closing resources of other generations.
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
            // When the controller’s state changes, it is essential to retain the user’s intention to close the transaction. The transaction should be returned to the original entry and retried later.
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

    /// After ClosePane is successful, the original intention of closing the split pane fails to be
    /// recreated. The ticket is retrieved only once from the exact entry. Late or duplicate success
    /// receipts cannot be used to close other panes again.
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

    /// When a generation occupies all the reducer resource slots, the intention to close and the
    /// original focus generation are retained. Only the first request can be captured; repeated
    /// requests cannot upgrade or replace the source. Unmeasured candidates can be immediately
    /// revoked. Blank candidates that have been measured but whose open tasks have failed will also
    /// be immediately cleaned up. The remaining candidates still in progress will continue to wait
    /// for real acknowledgments.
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
                // Only those CreatePane operations that are not yet completed need to be saved
                // here. Failed ClosePane/CloseTab operations have been handled through explicit
                // retry mechanisms. Repeated closures cannot be replaced with another action.
                WorkspaceResourceOperation::ClosePane { .. }
                | WorkspaceResourceOperation::CloseTab { .. } => None,
            });
        let Some((operation_id, split_tab_id, source_pane_id, split_pane_id)) = pending else {
            return false;
        };
        if intent.targets_split(&split_tab_id, &source_pane_id, &split_pane_id) {
            // When users close the source, candidate, or entire tag, the batch queue cannot continue. It is necessary to hide the queue first before continuing with the original closure of the gate.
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
                    // The open task has failed, and no more resource cleanup receipts will be
                    // generated. It is necessary to perform the cleanup immediately and resume the
                    // original closure intent. Otherwise, deferred_close will permanently wait for
                    // an non-existent ACK.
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
                    // Ready. Even if the cleanup fails, sessions/orphans may still be retained. It
                    // is recommended to use ClosePane instead of waiting for the acknowledgment
                    // from a completed creation task. Resources that are still in transit will
                    // continue to wait until they are written back after failure.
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
                // The system has not yet entered the measurement phase, so there are no resources held by any open tasks, and no late-returning ACKs need to be processed.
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

    /// Only those canceled candidates with precise retirement status and no session/orphan owners will be considered again, after the original closure intention and focus tickets are replayed once more.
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

    /// For Tab/Batch mode, the last pane still uses the original protection mechanism. In playback mode, only the first request’s ticket is carried forward; re-capturing the focus during ACK is prohibited.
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
                        // Cancel the precise split. The ACK has removed this preview; only the previous source can be consumed. It is not possible to re-capture the current focus here.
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

    /// Cancel the precise cancellation receipts and schedule them for the next round of updates in the window. Identity verification and the removal of entries ensure that duplicate callbacks are not replayed.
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

    /// All canceled tasks will be retried after they are returned; if there are still orphan tasks, the operations can be retained for users to retry cleaning.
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

    /// It can be seen that both the page content and the backend settings of the controller are verified separately, thereby preventing any conflicts with other applications or tools on the same platform. This ensures that the shared workspace or central tools page remains unobstructed by backend processes.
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

    /// The non-terminal tag is submitted and closed after passing through the editor guard, and
    /// then the independent entity is released. The subsequent page reads the latest selection of
    /// the reducer. There are no window callbacks; only one round of synchronization is delayed.
    /// When the navigation generation changes, it yields to the user’s newer selection. Extended
    /// instances can only be removed after both resource closure and controller submission are
    /// successful.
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

    /// If the resource closure fails, the failed candidates of the controller will be retained for explicit retrying by users.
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

    /// Only start the next item in the fixed snapshot after successful resource ACK in the current
    /// tab. Direct distribution prevents the loss of weak entity feedback. Only after the batch is
    /// successful will an asynchronous request be made to remove the temporary SFTP workbench. If
    /// it fails, the current view will not change.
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

    /// Batch closing only retains the first valid focus snapshot. Retries cannot replace it with the current menu/tag focus.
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

    /// Only when the request to CloseTab is successfully processed, can the ACK indicate that the targeted resource has indeed been removed from the batch.
    ///
    /// @author kongweiguang
    fn note_close_batch_tab_success(&mut self, tab_id: &TabId) {
        if let Some(pending) = self.pending_close_batch_focus.as_mut() {
            pending.note_tab_closed(tab_id);
        }
    }

    /// After closing the submission, synchronize the running state pane layout index according to the actual layout of the reducer, and release the tags that have been reclaimed.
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

/// Only the CloseTab candidates for the same file can be canceled; resources that are not released due to delays cannot be freed.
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

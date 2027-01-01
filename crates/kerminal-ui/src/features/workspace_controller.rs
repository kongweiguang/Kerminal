//! The workspace v3 restores, interacts with reducers, and coordinates persistent states; it does not hold GPUI or session resources.
//!
//! @author kongweiguang

use std::collections::{BTreeMap, BTreeSet};

use gpui_kit::SharedString;
use kerminal_application::{
    AppError, AppResult,
    workspace::{
        WorkspaceLocalMachineScope, WorkspaceMachineStatus, WorkspacePaneMode,
        WorkspaceSessionDocument, WorkspaceSessionExpectedRevision, WorkspaceSessionLoad,
        WorkspaceSessionPane, WorkspaceSessionRevision, WorkspaceSessionSaveOutcome,
        WorkspaceSessionSnapshot, WorkspaceSessionTab, WorkspaceTabGroup, WorkspaceTabGroupColor,
        WorkspaceTabGroupId, WorkspaceTargetRef, WorkspaceTargetUnavailableReason,
    },
};
use kerminal_domain::{
    identity::{PaneId, TabId},
    workspace::{SplitDirection, TerminalLayoutNode},
};

use super::{
    workspace_panes::WorkspacePaneEvent,
    workspace_tabs::{
        GroupTabMoveDirection, TabDropPlacement, WorkspaceCloseBatchIntent, WorkspaceTabEvent,
        WorkspaceTabGroupProjection, WorkspaceTabKind, WorkspaceTabProjection,
    },
};

/// The Root restores each independent business resource during the workspace process; panes/tabs are retained, and the SessionId does not become part of the snapshot during runtime.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkspaceRestoreItem {
    TerminalPane {
        tab_id: TabId,
        pane: Box<WorkspaceSessionPane>,
    },
    SftpTransfer {
        tab: Box<WorkspaceSessionTab>,
    },
    WorkspaceFile {
        tab: Box<WorkspaceSessionTab>,
    },
    Extension {
        tab: Box<WorkspaceSessionTab>,
    },
    UnsupportedTab {
        tab: Box<WorkspaceSessionTab>,
    },
}

/// The stable key for restoring resources allows the Root to update the state of the corresponding pane or tab only after the asynchronous process is completed.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum WorkspaceRestoreItemId {
    Pane(PaneId),
    Tab(TabId),
}

/// Recovery errors are categorized systematically; details regarding connections are displayed separately by Root, in accordance with existing security error policies.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceRestoreFailure {
    MissingTarget,
    UnavailableTarget(WorkspaceTargetUnavailableReason),
    UnsupportedTab,
    Cancelled,
    ResourceFailure,
}

/// Resources are displayed as either “creating”, “ready”, or “failed to be retried”. The temporary connection status is not saved back to the old session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceRestoreStatus {
    Pending,
    Ready,
    Failed(WorkspaceRestoreFailure),
}

/// After the Root executes the creation/closure of resources, it returns the results. Only when the results are successfully returned will the candidate layout be submitted.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkspaceResourceOperation {
    CreatePane {
        operation_id: String,
        tab_id: TabId,
        source_pane_id: PaneId,
        pane: Box<WorkspaceSessionPane>,
    },
    ClosePane {
        operation_id: String,
        tab_id: TabId,
        pane_id: PaneId,
    },
    CloseTab {
        operation_id: String,
        tab_id: TabId,
        tab: Box<WorkspaceSessionTab>,
        pane_ids: Vec<PaneId>,
    },
}

/// The snapshot provides narrow synchronization credentials for the temporary containers on this machine. The tab/pane/container must be completely consistent with the candidate snapshot.
#[derive(Clone, Copy)]
struct TransientLocalContainerBinding<'a> {
    tab_id: &'a TabId,
    pane_id: &'a PaneId,
    container_id: &'a str,
}

/// The split pane selector only holds the visible target summaries and typed IDs, without copying any authentication, routing, or Profile startup text.
///
/// @author kongweiguang
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceSplitTargetOption {
    pub target: WorkspaceTargetRef,
    pub title: String,
    pub detail: Option<String>,
    pub group_id: Option<String>,
}

/// One-time addition of multiple target split panes: Position, direction, and targets are transmitted in groups to avoid expanding the resource entry parameters.
///
/// @author kongweiguang
pub struct WorkspaceSplitInsertion {
    /// The adjacent panel of the new panel; when before=false, it refers to the last created panel.
    pub neighbor_pane_id: PaneId,
    pub target: WorkspaceTargetRef,
    pub title: String,
    pub direction: SplitDirection,
    pub before: bool,
}

impl WorkspaceResourceOperation {
    /// All asynchronous resource results are associated with a unique operation ID, preventing late completion of submitting another candidate workspace.
    pub fn operation_id(&self) -> &str {
        match self {
            Self::CreatePane { operation_id, .. }
            | Self::ClosePane { operation_id, .. }
            | Self::CloseTab { operation_id, .. } => operation_id,
        }
    }
}

/// The results of the reducer distinguish between changes to local snapshots and real resource operations that must be completed by the Root first.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkspaceControllerEffect {
    Unchanged,
    Changed { generation: u64 },
    ResourceOperation(WorkspaceResourceOperation),
}

/// By saving the complete CAS baseline and non-changeable candidates at once, the Root can be safely handed over to the application service for asynchronous execution.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceSaveRequest {
    pub request_id: String,
    pub generation: u64,
    pub base_document: WorkspaceSessionDocument,
    pub expected_revision: WorkspaceSessionExpectedRevision,
    pub base_snapshot: WorkspaceSessionSnapshot,
    /// Saves the complete UI state at the start of the process. The receipt can only be cleared if the UI still matches this snapshot.
    pub source_snapshot: WorkspaceSessionSnapshot,
    pub desired_snapshot: WorkspaceSessionSnapshot,
    pub candidate_document: WorkspaceSessionDocument,
}

/// The saving status explicitly indicates whether there are any conflicts or the results are unknown. This helps prevent the situation where repeated attempts to save the file may actually cover up the fact that the file has already been saved.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkspacePersistenceState {
    Clean,
    Dirty,
    Saving { request_id: String, generation: u64 },
    Conflict { latest: Box<WorkspaceSessionLoad> },
    OutcomeUnknown { request: Box<WorkspaceSaveRequest> },
    ReadbackConfirmedUncommitted { latest: Box<WorkspaceSessionLoad> },
    Failed,
}

/// A pure workspace state machine; The Root retains the runtime session/target mapping and executes all connected side effects.
pub struct WorkspaceController {
    base_document: WorkspaceSessionDocument,
    base_revision: WorkspaceSessionExpectedRevision,
    base_snapshot: WorkspaceSessionSnapshot,
    snapshot: WorkspaceSessionSnapshot,
    /// The last complete UI state corresponding to the persistent baseline. This allows transient elements to remain on the interface without being mistakenly identified as “dirty”.
    clean_working_snapshot: WorkspaceSessionSnapshot,
    generation: u64,
    save_state: WorkspacePersistenceState,
    in_flight_save: Option<WorkspaceSaveRequest>,
    pending_resource: Option<PendingResourceChange>,
    close_batch: Option<PendingTabCloseBatch>,
    restore_status: BTreeMap<WorkspaceRestoreItemId, WorkspaceRestoreStatus>,
    /// The secondary window only maintains snapshot in the running state; even if the persistent entry is accidentally accessed, no disk write request will be generated.
    memory_only: bool,
    /// The ownership of the label is still being transferred during the desktop handover process. Therefore, disk saving and other structural operations are currently prohibited.
    transfer_pending: bool,
}

/// The metadata of the tag and its entire pane is stored as a single transaction unit; the source location and selection are only used for failed rollbacks.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DetachedWorkspaceTab {
    pub(crate) tab: WorkspaceSessionTab,
    pub(crate) panes: Vec<WorkspaceSessionPane>,
    group: Option<WorkspaceTabGroup>,
    index: usize,
    active_tab_id: Option<TabId>,
    focused_pane_id: Option<PaneId>,
    selected_machine_id: Option<String>,
    restore_status: BTreeMap<WorkspaceRestoreItemId, WorkspaceRestoreStatus>,
}

/// Candidates are temporarily stored until the resource-related side effects are resolved. If the attempt fails, the corresponding operations can be retained for explicit retrying or abandonment.
struct PendingResourceChange {
    operation: WorkspaceResourceOperation,
    candidate: WorkspaceSessionSnapshot,
    failed: Option<WorkspaceRestoreFailure>,
}

/// Batch closing only saves the target and the next index, without copying the workspace tab or resource owner.
#[derive(Clone, Debug, Eq, PartialEq)]
struct PendingTabCloseBatch {
    intent: WorkspaceCloseBatchIntent,
    next_index: usize,
}

impl WorkspaceController {
    /// Create a baseline based on the verified v3 documentation. The controller will not re-read the disk contents or attempt to guess missing targets.
    pub fn from_loaded(
        document: WorkspaceSessionDocument,
        revision: WorkspaceSessionRevision,
    ) -> AppResult<Self> {
        Self::from_baseline(
            document,
            WorkspaceSessionExpectedRevision::Revision(revision),
        )
    }

    /// In the case of missing states, a clear “no-clobber” revision is used. Documents that are created for the first time are not treated as existing documents at all.
    pub fn from_missing() -> AppResult<Self> {
        Self::from_baseline(
            WorkspaceSessionDocument::empty_v3(),
            WorkspaceSessionExpectedRevision::Missing,
        )
    }

    /// Both load states share the same initialization path, ensuring that the snapshot and CAS baseline originate from the same verified document.
    ///
    /// @author kongweiguang
    fn from_baseline(
        document: WorkspaceSessionDocument,
        base_revision: WorkspaceSessionExpectedRevision,
    ) -> AppResult<Self> {
        let snapshot = document.workspace_snapshot()?;
        let restore_status = initial_restore_status(&snapshot);
        Ok(Self {
            base_document: document,
            base_revision,
            base_snapshot: snapshot.clone(),
            snapshot: snapshot.clone(),
            clean_working_snapshot: snapshot,
            generation: 0,
            save_state: WorkspacePersistenceState::Clean,
            in_flight_save: None,
            pending_resource: None,
            close_batch: None,
            restore_status,
            memory_only: false,
            transfer_pending: false,
        })
    }

    /// The secondary window uses a separate empty baseline, and any CAS requests are blocked within the controller, preventing the caller from missing the persistent gatekeeping process.
    ///
    /// @author kongweiguang
    pub(crate) fn from_memory() -> AppResult<Self> {
        let mut controller = Self::from_missing()?;
        controller.memory_only = true;
        Ok(controller)
    }

    /// First, check the entire layout and all panes, then extract them all at once. Operations related to resources in transit or saving receipts cannot be interleaved with the transfer process.
    ///
    /// @author kongweiguang
    pub(crate) fn detach_terminal_tab(
        &mut self,
        tab_id: &TabId,
    ) -> AppResult<DetachedWorkspaceTab> {
        self.ensure_transfer_available(false, false)?;
        let index = self
            .snapshot
            .terminal_tabs
            .iter()
            .position(|tab| tab.id() == tab_id)
            .ok_or_else(|| AppError::not_found("工作区标签不存在"))?;
        let tab = self.snapshot.terminal_tabs[index].clone();
        let layout = tab
            .terminal_layout()
            .ok_or_else(|| AppError::invalid("只能转移终端标签"))?;
        let pane_ids = layout.pane_ids();
        let panes = pane_ids
            .iter()
            .map(|id| {
                self.snapshot
                    .terminal_panes
                    .iter()
                    .find(|pane| &pane.id == id)
                    .cloned()
                    .ok_or_else(|| AppError::invalid("终端布局缺少分屏元数据"))
            })
            .collect::<AppResult<Vec<_>>>()?;
        let group = tab
            .tab_group_id()
            .and_then(|id| self.snapshot.tab_groups.get(id))
            .cloned();
        let restore_status = pane_ids
            .iter()
            .filter_map(|id| {
                let key = WorkspaceRestoreItemId::Pane(id.clone());
                self.restore_status
                    .get(&key)
                    .copied()
                    .map(|status| (key, status))
            })
            .collect();
        let detached = DetachedWorkspaceTab {
            tab,
            panes,
            group,
            index,
            active_tab_id: self.snapshot.active_tab_id.clone(),
            focused_pane_id: self.snapshot.focused_pane_id.clone(),
            selected_machine_id: self.snapshot.selected_machine_id.clone(),
            restore_status,
        };
        let detached_group_id = detached.tab.tab_group_id().cloned();
        let mut candidate = self.snapshot.clone();
        remove_tab_from_snapshot(&mut candidate, index);
        prune_empty_tab_group(&mut candidate, detached_group_id.as_ref());
        candidate
            .validate()
            .map_err(|_| AppError::invalid("转移后的工作区快照无效"))?;
        self.snapshot = candidate;
        self.reconcile_restore_status_after_runtime_sync();
        self.transfer_pending = true;
        self.mark_changed();
        Ok(detached)
    }

    /// The target should first verify the complete candidates before submitting them. The rollback retains the original order and selections, while the new window activates the transferred tags.
    ///
    /// @author kongweiguang
    pub(crate) fn insert_detached_terminal_tab(
        &mut self,
        detached: &DetachedWorkspaceTab,
        rollback: bool,
    ) -> AppResult<()> {
        self.ensure_transfer_available(rollback, !rollback)?;
        let tab_id = detached.tab.id();
        let layout = detached
            .tab
            .terminal_layout()
            .ok_or_else(|| AppError::invalid("只能转移终端标签"))?;
        let pane_ids = layout.pane_ids();
        if pane_ids.len() != detached.panes.len()
            || pane_ids
                .iter()
                .any(|id| !detached.panes.iter().any(|pane| &pane.id == id))
            || self
                .snapshot
                .terminal_tabs
                .iter()
                .any(|tab| tab.id() == tab_id)
            || detached.panes.iter().any(|pane| {
                self.snapshot
                    .terminal_panes
                    .iter()
                    .any(|current| current.id == pane.id)
            })
        {
            return Err(AppError::conflict("终端标签或分屏身份已被占用"));
        }
        let mut candidate = self.snapshot.clone();
        if let Some(group_id) = detached.tab.tab_group_id() {
            let group = detached
                .group
                .as_ref()
                .ok_or_else(|| AppError::invalid("标签组元数据缺失"))?;
            if candidate
                .tab_groups
                .get(group_id)
                .is_some_and(|current| current != group)
            {
                return Err(AppError::conflict("目标窗口中存在不同的同名标签组"));
            }
            candidate
                .tab_groups
                .entry(group_id.clone())
                .or_insert_with(|| group.clone());
        }
        let index = if rollback {
            detached.index.min(candidate.terminal_tabs.len())
        } else {
            candidate.terminal_tabs.len()
        };
        candidate.terminal_tabs.insert(index, detached.tab.clone());
        candidate
            .terminal_panes
            .extend(detached.panes.iter().cloned());
        if rollback {
            candidate.active_tab_id = detached.active_tab_id.clone();
            candidate.focused_pane_id = detached.focused_pane_id.clone();
            candidate.selected_machine_id = detached.selected_machine_id.clone();
        } else {
            candidate.active_tab_id = Some(tab_id.clone());
            candidate.focused_pane_id = detached
                .focused_pane_id
                .as_ref()
                .filter(|id| pane_ids.contains(id))
                .cloned()
                .or_else(|| pane_ids.first().cloned());
            candidate.selected_machine_id = candidate.focused_pane_id.as_ref().and_then(|id| {
                detached
                    .panes
                    .iter()
                    .find(|pane| &pane.id == id)
                    .map(|pane| pane.machine_id.clone())
            });
        }
        candidate
            .validate()
            .map_err(|_| AppError::invalid("转移后的工作区快照无效"))?;
        self.snapshot = candidate;
        self.reconcile_restore_status_after_runtime_sync();
        self.restore_status.extend(detached.restore_status.clone());
        if rollback {
            self.transfer_pending = false;
        }
        self.mark_changed();
        Ok(())
    }

    /// The source window can only be saved after the recipient confirms it. If there is no matching transaction, other gateways should not be accidentally disabled.
    ///
    /// @author kongweiguang
    pub(crate) fn finish_terminal_tab_transfer(&mut self) -> bool {
        if !self.transfer_pending {
            return false;
        }
        self.transfer_pending = false;
        true
    }

    /// The source window must wait for the CAS to finish; the target can receive all candidates during the saving process. The old receipts only confirm the original snapshot.
    ///
    /// @author kongweiguang
    fn ensure_transfer_available(&self, rollback: bool, receiving: bool) -> AppResult<()> {
        if self.transfer_pending != rollback {
            return Err(AppError::conflict("工作区窗口转移事务状态不匹配"));
        }
        if self.pending_resource.is_some()
            || matches!(
                &self.save_state,
                WorkspacePersistenceState::Conflict { .. }
                    | WorkspacePersistenceState::OutcomeUnknown { .. }
                    | WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
            )
        {
            return Err(AppError::conflict("工作区有未完成的资源或保存操作"));
        }
        if self.close_batch.is_some() || (self.in_flight_save.is_some() && !receiving) {
            return Err(AppError::conflict("请等待工作区关闭或保存完成后再转移标签"));
        }
        Ok(())
    }

    /// Return a read-only snapshot for the Root to create independent runtime resources for each pane.
    pub fn snapshot(&self) -> &WorkspaceSessionSnapshot {
        &self.snapshot
    }

    /// The file host shares the file recovery identity with internal documents, but does not forge the pane; extended content retains its own provider identity.
    /// @author kongweiguang
    pub fn tab_projections(&self) -> Vec<WorkspaceTabProjection> {
        ordered_tab_indices(&self.snapshot)
            .into_iter()
            .filter_map(|index| self.snapshot.terminal_tabs.get(index))
            .map(|tab| {
                let (kind, layout) = match tab {
                    WorkspaceSessionTab::Terminal { layout, .. } => {
                        (WorkspaceTabKind::Terminal, Some(layout.clone()))
                    }
                    WorkspaceSessionTab::SftpTransfer { .. } => {
                        (WorkspaceTabKind::SftpTransfer, None)
                    }
                    WorkspaceSessionTab::FileWorkspace { .. } => {
                        (WorkspaceTabKind::FileWorkspace, None)
                    }
                    WorkspaceSessionTab::WorkspaceFile { .. } => {
                        (WorkspaceTabKind::WorkspaceFile, None)
                    }
                    WorkspaceSessionTab::Extension { content_id, .. } => (
                        WorkspaceTabKind::Extension(SharedString::from(content_id.clone())),
                        None,
                    ),
                    WorkspaceSessionTab::Unsupported { kind, .. } => (
                        WorkspaceTabKind::Unsupported(SharedString::from(kind.clone())),
                        None,
                    ),
                };
                WorkspaceTabProjection {
                    id: tab.id().clone(),
                    title: SharedString::from(tab.title().to_owned()),
                    group_id: tab
                        .tab_group_id()
                        .map(|group_id| group_id.as_str().to_owned()),
                    active: self.snapshot.active_tab_id.as_ref() == Some(tab.id()),
                    kind,
                    layout,
                }
            })
            .collect()
    }

    /// Returns the complete list of tag groups, including those without any tags assigned yet. This information is used by the UI to generate reliable drag-and-drop targets.
    pub fn tab_group_projections(&self) -> Vec<WorkspaceTabGroupProjection> {
        ordered_tab_group_ids(&self.snapshot)
            .into_iter()
            .enumerate()
            .filter_map(|(order, id)| {
                self.snapshot
                    .tab_groups
                    .get(&id)
                    .map(|group| WorkspaceTabGroupProjection {
                        id: id.as_str().to_owned(),
                        title: SharedString::from(group.title.clone()),
                        color: group.color.clone(),
                        collapsed: group.collapsed,
                        order,
                    })
            })
            .collect()
    }

    /// The file host waits for the target to restore the receipt, and does not create a session for internal directories; the extended tag is still restored based on the provider's identity.
    /// @author kongweiguang
    pub fn restore_plan(&self) -> Vec<WorkspaceRestoreItem> {
        let panes = self
            .snapshot
            .terminal_panes
            .iter()
            .map(|pane| (pane.id.clone(), pane.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut items = Vec::new();
        for tab in &self.snapshot.terminal_tabs {
            match tab {
                WorkspaceSessionTab::Terminal { id, layout, .. } => {
                    for pane_id in layout.pane_ids() {
                        if let Some(pane) = panes.get(&pane_id) {
                            items.push(WorkspaceRestoreItem::TerminalPane {
                                tab_id: id.clone(),
                                pane: Box::new(pane.clone()),
                            });
                        }
                    }
                }
                WorkspaceSessionTab::SftpTransfer { .. } => {
                    items.push(WorkspaceRestoreItem::SftpTransfer {
                        tab: Box::new(tab.clone()),
                    });
                }
                WorkspaceSessionTab::FileWorkspace { .. }
                | WorkspaceSessionTab::WorkspaceFile { .. } => {
                    items.push(WorkspaceRestoreItem::WorkspaceFile {
                        tab: Box::new(tab.clone()),
                    });
                }
                WorkspaceSessionTab::Extension { .. } => {
                    items.push(WorkspaceRestoreItem::Extension {
                        tab: Box::new(tab.clone()),
                    });
                }
                WorkspaceSessionTab::Unsupported { .. } => {
                    items.push(WorkspaceRestoreItem::UnsupportedTab {
                        tab: Box::new(tab.clone()),
                    });
                }
            }
        }
        items
    }

    /// Root reports the results of each successful recovery operation. Failed operations are categorized for easy troubleshooting and provide clear error messages.
    pub fn record_restore_result(
        &mut self,
        item_id: WorkspaceRestoreItemId,
        result: Result<(), WorkspaceRestoreFailure>,
    ) -> AppResult<()> {
        let status = self
            .restore_status
            .get_mut(&item_id)
            .ok_or_else(|| AppError::not_found("工作区恢复项不存在"))?;
        *status = match result {
            Ok(()) => WorkspaceRestoreStatus::Ready,
            Err(failure) => WorkspaceRestoreStatus::Failed(failure),
        };
        Ok(())
    }

    /// Query the recovery status of a specific resource, without recording any temporary connection information in the session file.
    pub fn restore_status(
        &self,
        item_id: &WorkspaceRestoreItemId,
    ) -> Option<WorkspaceRestoreStatus> {
        self.restore_status.get(item_id).copied()
    }

    /// Query the saved end-to-end status to let the Root know whether it is in a "dirty" state, being saved, in conflict, or requires a read-back.
    pub fn persistence_state(&self) -> &WorkspacePersistenceState {
        &self.save_state
    }

    /// Dirty operations, asynchronous resource operations, and unknown submissions all prevent the normal exit path from clearing the workspace.
    pub fn has_unsaved_or_pending_work(&self) -> bool {
        self.snapshot != self.clean_working_snapshot
            || self.transfer_pending
            || self.pending_resource.is_some()
            || self.close_batch.is_some()
            || self.in_flight_save.is_some()
            || matches!(
                &self.save_state,
                WorkspacePersistenceState::Conflict { .. }
                    | WorkspacePersistenceState::OutcomeUnknown { .. }
                    | WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
            )
    }

    /// The Root only syncs the typed snapshot after the actual resource is successfully created or
    /// changed. New panes that are not explicitly bound must have a recoverable target. In-progress
    /// CAS requests remain immutable; old receipts only confirm their own source snapshot.
    /// Resources that arrive later will still remain in the Dirty state.
    ///
    /// @author kongweiguang
    pub fn synchronize_snapshot(
        &mut self,
        snapshot: WorkspaceSessionSnapshot,
    ) -> AppResult<WorkspaceControllerEffect> {
        self.synchronize_snapshot_inner(snapshot, None)
    }

    /// The extracted plugin drafts are first placed in the same workspace state machine, allowing ongoing CAS processes and unknown submissions to continue to be handled by the original gate.
    /// @author kongweiguang
    pub fn update_plugin_tab_state(
        &mut self,
        tab_id: &TabId,
        state_version: u32,
        state: serde_json::Value,
    ) -> AppResult<bool> {
        let mut snapshot = self.snapshot.clone();
        let tab = snapshot
            .terminal_tabs
            .iter_mut()
            .find(|tab| tab.id() == tab_id)
            .ok_or_else(|| AppError::not_found("扩展标签不存在"))?;
        let WorkspaceSessionTab::Extension {
            state_version: current_version,
            state: current_state,
            ..
        } = tab
        else {
            return Err(AppError::invalid("工作区标签不是扩展内容"));
        };
        if *current_version == state_version && *current_state == state {
            return Ok(false);
        }
        *current_version = state_version;
        *current_state = state;
        self.synchronize_snapshot(snapshot)?;
        Ok(true)
    }

    /// Only the UI snapshot with an empty target is allowed for the temporary containers on this machine, as verified by the Root. This panel is still bound to the running owner.
    ///
    /// @author kongweiguang
    pub(crate) fn synchronize_snapshot_for_transient_local_container(
        &mut self,
        snapshot: WorkspaceSessionSnapshot,
        tab_id: &TabId,
        pane_id: &PaneId,
        container_id: &str,
    ) -> AppResult<WorkspaceControllerEffect> {
        self.synchronize_snapshot_inner(
            snapshot,
            Some(TransientLocalContainerBinding {
                tab_id,
                pane_id,
                container_id,
            }),
        )
    }

    /// Reuse the unique snapshot with the CAS/reducer gate. Exceptionally, it can be bound only once to the Root explicitly specified local transient container.
    ///
    /// @author kongweiguang
    fn synchronize_snapshot_inner(
        &mut self,
        snapshot: WorkspaceSessionSnapshot,
        transient_local_container: Option<TransientLocalContainerBinding<'_>>,
    ) -> AppResult<WorkspaceControllerEffect> {
        self.ensure_no_pending_resource()?;
        let state_is_saving = matches!(&self.save_state, WorkspacePersistenceState::Saving { .. });
        if state_is_saving != self.in_flight_save.is_some() {
            return Err(AppError::conflict("工作区保存状态与在途请求不一致"));
        }
        snapshot
            .validate()
            .map_err(|_| AppError::invalid("运行态工作区快照无法通过验证"))?;
        if snapshot == self.snapshot {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }
        validate_new_runtime_targets(&self.snapshot, &snapshot, transient_local_container)?;

        self.snapshot = snapshot;
        self.reconcile_restore_status_after_runtime_sync();
        self.mark_changed();
        Ok(WorkspaceControllerEffect::Changed {
            generation: self.generation,
        })
    }

    /// Tag interactions are updated in the snapshot regarding selection/order/grouping. The
    /// drop-point is clearly defined by the UI and submitted by the reducer with stable identities.
    /// The final blank placement allows one reducer to simultaneously disassemble and append data,
    /// avoiding the need for two separate saves. The close operation still waits for the Root to
    /// release the actual resources before proceeding.
    ///
    /// @author kongweiguang
    pub fn apply_tab_event(
        &mut self,
        event: WorkspaceTabEvent,
    ) -> AppResult<WorkspaceControllerEffect> {
        // Failed split pane candidates or close operations still occupy resource slots, but users
        // must be able to switch tabs to view the reasons for the failures. Only pure selection
        // events are allowed to proceed; structural changes such as layout adjustments, closures,
        // and grouping still wait for retrying or abandonment.
        self.ensure_selection_allowed_during_failed_resource(matches!(
            &event,
            WorkspaceTabEvent::Activate(_)
        ))?;
        let effect = match event {
            // The clipboard, navigation, and editor functions related to file tags are UI features that belong to the Root layer. These features are not stored in the snapshot reducer.
            WorkspaceTabEvent::FileAction { .. } => Ok(WorkspaceControllerEffect::Unchanged),
            WorkspaceTabEvent::TransferWindow(_) => {
                Err(AppError::unsupported("窗口转移必须由工作区根层完成"))
            }
            WorkspaceTabEvent::Activate(tab_id) => self.activate_tab(&tab_id),
            WorkspaceTabEvent::Close(tab_id) => self.begin_close_tab(&tab_id),
            WorkspaceTabEvent::CloseBatch(intent) => self.begin_close_batch(intent),
            WorkspaceTabEvent::Reorder {
                tab_id,
                target_index,
            } => self.reorder_tab(&tab_id, target_index),
            WorkspaceTabEvent::DropOnTab {
                tab_id,
                target_tab_id,
                placement,
            } => self.drop_tab_on_tab(&tab_id, &target_tab_id, placement),
            WorkspaceTabEvent::MoveToUngroupedEnd(tab_id) => {
                self.move_tab_to_ungrouped_end(&tab_id)
            }
            WorkspaceTabEvent::MoveWithinGroup {
                tab_id,
                group_id,
                direction,
            } => self.move_tab_within_group(&tab_id, &group_id, direction),
            WorkspaceTabEvent::MoveToGroup { tab_id, group_id } => {
                self.move_tab_to_group(&tab_id, group_id.as_deref())
            }
            WorkspaceTabEvent::CreateGroupForTab { tab_id, title } => {
                self.create_tab_group_for_tab(&tab_id, &title)
            }
            WorkspaceTabEvent::RenameTab { tab_id, title } => self.rename_tab(&tab_id, &title),
            WorkspaceTabEvent::RenameGroup { group_id, title } => {
                self.rename_tab_group(&group_id, &title)
            }
            WorkspaceTabEvent::SetGroupColor { group_id, color } => {
                self.set_tab_group_color(&group_id, color)
            }
            WorkspaceTabEvent::SetGroupCollapsed {
                group_id,
                collapsed,
            } => self.set_tab_group_collapsed(&group_id, collapsed),
            WorkspaceTabEvent::MoveGroup {
                group_id,
                before_group_id,
            } => self.move_tab_group(&group_id, before_group_id.as_deref()),
            WorkspaceTabEvent::MoveGroupStep {
                group_id,
                direction,
            } => self.move_tab_group_step(&group_id, direction),
            WorkspaceTabEvent::DropGroupOnTab {
                group_id,
                target_tab_id,
                placement,
            } => self.drop_group_on_tab(&group_id, &target_tab_id, placement),
            WorkspaceTabEvent::Ungroup(group_id) => self.ungroup_tabs(&group_id),
        }?;
        self.mirror_selection_into_failed_split_candidate();
        Ok(effect)
    }

    /// The split pane interacts with the parent tab for precise positioning; a new stable ID is
    /// generated in the split pane. The Root only submits the tree after a session is successfully
    /// created. Controls whose keyboards are turned off must first be categorized as "Close" in the
    /// Root. Mass sending only affects the active selection and does not persist to the layout
    /// reducer.
    ///
    /// @author kongweiguang
    pub fn apply_pane_event(
        &mut self,
        tab_id: &TabId,
        event: WorkspacePaneEvent,
    ) -> AppResult<WorkspaceControllerEffect> {
        self.ensure_selection_allowed_during_failed_resource(matches!(
            &event,
            WorkspacePaneEvent::Activate(_)
        ))?;
        let effect = match event {
            WorkspacePaneEvent::Activate(pane_id) => self.activate_pane(tab_id, &pane_id),
            WorkspacePaneEvent::Split {
                pane_id,
                direction,
                before,
            } => self.begin_split(tab_id, &pane_id, direction, before, None),
            WorkspacePaneEvent::ChooseSplitTarget { .. } => {
                Err(AppError::unsupported("分屏目标选择必须由工作区根层完成"))
            }
            WorkspacePaneEvent::CancelSplitTarget { .. } => Err(AppError::unsupported(
                "分屏目标取消必须由工作区根层核对请求身份",
            )),
            WorkspacePaneEvent::Close(pane_id) => self.begin_close_pane(tab_id, &pane_id),
            WorkspacePaneEvent::CloseFromKeyboard { .. } => {
                Err(AppError::unsupported("键盘关闭来源必须先由工作区根层核对"))
            }
            WorkspacePaneEvent::ToggleBroadcastTarget { .. }
            | WorkspacePaneEvent::ShowBroadcast { .. } => {
                Err(AppError::unsupported("群发目标必须由工作区根层处理"))
            }
            WorkspacePaneEvent::Swap { first, second } => self.swap_panes(tab_id, &first, &second),
            WorkspacePaneEvent::Resize { split_id, sizes } => {
                self.resize_split(tab_id, &split_id, sizes)
            }
        }?;
        self.mirror_selection_into_failed_split_candidate();
        Ok(effect)
    }

    /// Returns the incomplete resource operations, allowing the Root to retry with the same ID after receiving failure notifications.
    pub fn pending_resource_operation(&self) -> Option<&WorkspaceResourceOperation> {
        self.pending_resource
            .as_ref()
            .map(|pending| &pending.operation)
    }

    /// The read-only return value contains the candidate snapshots held by the CreatePane operation. The measurement preview cannot be modified in advance, and the persistent workspace should not be changed either.
    ///
    /// @author kongweiguang
    pub fn pending_create_pane_candidate(
        &self,
        operation_id: &str,
    ) -> Option<&WorkspaceSessionSnapshot> {
        let pending = self.pending_resource.as_ref()?;
        if pending.operation.operation_id() != operation_id
            || !matches!(
                &pending.operation,
                WorkspaceResourceOperation::CreatePane { .. }
            )
        {
            return None;
        }
        Some(&pending.candidate)
    }

    /// Only resource receipts that completely match the current pending ID can be submitted as candidate workspaces.
    pub fn complete_resource_operation(
        &mut self,
        operation_id: &str,
        result: Result<(), WorkspaceRestoreFailure>,
    ) -> AppResult<WorkspaceControllerEffect> {
        let pending = self
            .pending_resource
            .as_ref()
            .ok_or_else(|| AppError::not_found("没有待完成的工作区资源操作"))?;
        if pending.operation.operation_id() != operation_id {
            return Err(AppError::conflict("工作区资源操作回执已过期"));
        }
        match result {
            Ok(()) => {
                let completed_tab_id = match &pending.operation {
                    WorkspaceResourceOperation::CloseTab { tab_id, .. } => Some(tab_id.clone()),
                    WorkspaceResourceOperation::CreatePane { .. }
                    | WorkspaceResourceOperation::ClosePane { .. } => None,
                };
                if let Some(batch) = &self.close_batch
                    && let Some(expected_tab_id) = batch.intent.tab_ids().get(batch.next_index)
                    && completed_tab_id.as_ref() != Some(expected_tab_id)
                {
                    return Err(AppError::conflict("关闭回执与批量关闭当前目标不一致"));
                }
                let pending = self
                    .pending_resource
                    .take()
                    .ok_or_else(|| AppError::conflict("工作区资源操作状态已变化"))?;
                let mut candidate = pending.candidate;
                // During the failure to close, the selected items can still be displayed. Users may
                // switch to other tabs or panes before retrying. Replaying the candidate layout
                // cloned at the start of the close operation will bring the selected items back to
                // their original positions and persist them again. Only the selection fields are
                // corrected here; the candidate layouts and the removed panes are still determined
                // by the close operation itself.
                if matches!(
                    &pending.operation,
                    WorkspaceResourceOperation::ClosePane { .. }
                        | WorkspaceResourceOperation::CloseTab { .. }
                ) {
                    let (active_tab_id, focused_pane_id, selected_machine_id) =
                        reconciled_close_candidate_selection(&self.snapshot, &candidate);
                    candidate.active_tab_id = active_tab_id;
                    candidate.focused_pane_id = focused_pane_id;
                    candidate.selected_machine_id = selected_machine_id;
                }
                self.snapshot = candidate;
                self.sync_restore_status_after_change(&pending.operation);
                if completed_tab_id.is_some()
                    && let Some(batch) = self.close_batch.as_mut()
                {
                    batch.next_index += 1;
                }
                self.mark_changed();
                Ok(WorkspaceControllerEffect::Changed {
                    generation: self.generation,
                })
            }
            Err(failure) => {
                if let Some(pending) = self.pending_resource.as_mut() {
                    pending.failed = Some(failure);
                }
                Ok(WorkspaceControllerEffect::Unchanged)
            }
        }
    }

    /// When splitting the pane, it is necessary to write back the candidates after a task has been
    /// completed and failed. Otherwise, if the retry entry fails to retrieve the failed items, the
    /// resource slot will permanently refuse subsequent tags and new terminals. Only the same tab
    /// and candidate pane are matched. The return value no longer indicates whether a match was
    /// found; the producer only cares about the final state of the candidates.
    /// @author kongweiguang
    pub fn fail_pending_create_pane(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        failure: WorkspaceRestoreFailure,
    ) {
        let Some(operation_id) = self.pending_resource.as_ref().and_then(|pending| {
            let WorkspaceResourceOperation::CreatePane {
                operation_id,
                tab_id: pending_tab,
                pane,
                ..
            } = &pending.operation
            else {
                return None;
            };
            (pending_tab == tab_id && pane.id == *pane_id).then(|| operation_id.clone())
        }) else {
            return;
        };
        let _ = self.complete_resource_operation(&operation_id, Err(failure));
    }

    /// Ready. After the cleanup fails, CreatePane will no longer generate resource ACKs. Replace
    /// the precise failure candidates with ClosePane, ensuring that retained sessions/orphans have
    /// a closed lifecycle, thereby avoiding deferred closes due to non-existent acknowledgments.
    /// All identity fields must match simultaneously to prevent replacing another concurrent
    /// resource operation.
    /// @author kongweiguang
    pub fn replace_failed_create_pane_with_close(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        operation_id: &str,
    ) -> Option<WorkspaceResourceOperation> {
        let matches = self.pending_resource.as_ref().is_some_and(|pending| {
            pending.failed.is_some()
                && matches!(
                    &pending.operation,
                    WorkspaceResourceOperation::CreatePane {
                        operation_id: pending_id,
                        tab_id: pending_tab,
                        pane,
                        ..
                    } if pending_id == operation_id
                        && pending_tab == tab_id
                        && pane.id == *pane_id
                )
        });
        if !matches {
            return None;
        }
        let operation = WorkspaceResourceOperation::ClosePane {
            operation_id: uuid::Uuid::new_v4().to_string(),
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
        self.pending_resource = Some(PendingResourceChange {
            operation: operation.clone(),
            candidate: self.snapshot.clone(),
            failed: None,
        });
        Some(operation)
    }

    /// If the admission fails, there are no real resources available for retrying. Only candidates
    /// with precise operations can be discarded to avoid accidentally clearing subsequent resource
    /// operations or closing them in batches.
    /// @author kongweiguang
    pub fn discard_pending_resource_operation_if(&mut self, operation_id: &str) {
        if !self
            .pending_resource
            .as_ref()
            .is_some_and(|pending| pending.operation.operation_id() == operation_id)
        {
            return;
        }
        self.discard_pending_resource_operation();
    }

    /// Return to the original resource request. The Root can retry after confirmation by the user, without accidentally changing the target or re-generating IDs.
    pub fn retry_pending_resource_operation(&self) -> Option<WorkspaceResourceOperation> {
        self.pending_resource
            .as_ref()
            .filter(|pending| pending.failed.is_some())
            .map(|pending| pending.operation.clone())
    }

    /// Clear the failure flag when the dispatched items have been sent but the actual receipts have
    /// not yet been returned. This ensures that the placeholder items immediately return to the
    /// "waiting for receipts" state, preventing ongoing operations from still showing as
    /// "Retry/Keep" and avoiding unnecessary re-sending or misretention by users. Only exact
    /// operation IDs are matched, without affecting subsequent replacements.
    ///
    /// @author kongweiguang
    pub fn mark_resource_operation_retrying(&mut self, operation_id: &str) -> bool {
        let Some(pending) = self.pending_resource.as_mut() else {
            return false;
        };
        if pending.operation.operation_id() != operation_id {
            return false;
        }
        pending.failed.take().is_some()
    }

    /// When the user cancels a failed operation, the candidates are discarded, but the original layout and the still-running session are retained.
    pub fn discard_pending_resource_operation(&mut self) -> bool {
        let discarded = self.pending_resource.take().is_some();
        if discarded {
            self.close_batch = None;
        }
        discarded
    }

    /// Failed batches only accept snapshots with the same intent and those whose IDs have not been processed yet. Closed items will not be re-added.
    pub fn retry_pending_close_batch(
        &self,
        intent: &WorkspaceCloseBatchIntent,
    ) -> Option<WorkspaceResourceOperation> {
        let batch = self.close_batch.as_ref()?;
        if !same_close_batch_intent(&batch.intent, intent)
            || batch.intent.tab_ids().get(batch.next_index..) != Some(intent.tab_ids())
        {
            return None;
        }
        self.retry_pending_resource_operation()
    }

    /// The report shows the remaining fixed number of failed batches, starting from the current batch that failed. The “Root” field indicates the range for which further elimination will not be carried out.
    pub fn pending_close_batch_remaining_count(&self) -> Option<usize> {
        self.close_batch.as_ref().map(|batch| {
            batch
                .intent
                .tab_ids()
                .len()
                .saturating_sub(batch.next_index)
        })
    }

    /// The next item in the snapshot will only start after the current closed items are successfully submitted. The batch ends when there are no remaining targets.
    pub fn advance_close_batch(&mut self) -> AppResult<Option<WorkspaceResourceOperation>> {
        if self.pending_resource.is_some() {
            return Ok(None);
        }
        let Some(batch) = self.close_batch.as_ref() else {
            return Ok(None);
        };
        let Some(tab_id) = batch.intent.tab_ids().get(batch.next_index).cloned() else {
            self.close_batch = None;
            return Ok(None);
        };
        match self.begin_close_tab(&tab_id)? {
            WorkspaceControllerEffect::ResourceOperation(operation) => Ok(Some(operation)),
            _ => Err(AppError::conflict("批量关闭的下一项未建立资源操作")),
        }
    }

    /// Compatible with save calls for projections in non-running state; the Root containing temporary resources should call begin_save_projected.
    pub fn begin_save(&mut self) -> AppResult<Option<WorkspaceSaveRequest>> {
        let snapshot = self.snapshot.clone();
        self.begin_save_projected(snapshot)
    }

    /// Before establishing a CAS in-flight, it is necessary to receive the persistent projection. This ensures that the receipt status matches the actual document submission using the same snapshot.
    ///
    /// The complete snapshot of the UI is always stored in the controller; only candidates and CAS
    /// desired use projections. If the projection equals the persistent baseline, no disk I/O is
    /// required, and the current complete UI state is marked as cleaned. The memory controller
    /// always refuses to generate write requests to prevent the secondary window from overwriting
    /// the main workspace.
    ///
    /// @author kongweiguang
    pub fn begin_save_projected(
        &mut self,
        projected_snapshot: WorkspaceSessionSnapshot,
    ) -> AppResult<Option<WorkspaceSaveRequest>> {
        if self.transfer_pending {
            return Ok(None);
        }
        if self.memory_only {
            projected_snapshot
                .validate()
                .map_err(|_| AppError::invalid("内存工作区快照无法通过验证"))?;
            return Ok(None);
        }
        if self.pending_resource.is_some() || self.in_flight_save.is_some() {
            return Ok(None);
        }
        if !matches!(
            &self.save_state,
            WorkspacePersistenceState::Clean
                | WorkspacePersistenceState::Dirty
                | WorkspacePersistenceState::Failed
        ) {
            return Ok(None);
        }
        projected_snapshot
            .validate()
            .map_err(|_| AppError::invalid("工作区持久化投影无法通过验证"))?;
        if projected_snapshot == self.base_snapshot {
            self.clean_working_snapshot = self.snapshot.clone();
            self.save_state = WorkspacePersistenceState::Clean;
            return Ok(None);
        }

        let mut candidate_document = self.base_document.clone();
        candidate_document.update_known_fields(&projected_snapshot)?;
        let request = WorkspaceSaveRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            generation: self.generation,
            base_document: self.base_document.clone(),
            expected_revision: self.base_revision.clone(),
            base_snapshot: self.base_snapshot.clone(),
            source_snapshot: self.snapshot.clone(),
            desired_snapshot: projected_snapshot,
            candidate_document,
        };
        self.save_state = WorkspacePersistenceState::Saving {
            request_id: request.request_id.clone(),
            generation: request.generation,
        };
        self.in_flight_save = Some(request.clone());
        Ok(Some(request))
    }

    /// Only actual documents that match the submission intent will be accepted as the baseline. Invalid receipts will be sent to unknown gateways to avoid discarding external extensions or blind writing.
    ///
    /// @author kongweiguang
    pub fn finish_save(
        &mut self,
        request_id: &str,
        outcome: WorkspaceSessionSaveOutcome,
    ) -> AppResult<()> {
        let request = self
            .in_flight_save
            .as_ref()
            .filter(|request| request.request_id == request_id)
            .cloned()
            .ok_or_else(|| AppError::conflict("工作区保存回执已过期"))?;
        self.in_flight_save = None;
        match outcome {
            WorkspaceSessionSaveOutcome::Saved { revision, document } => {
                if document.workspace_snapshot().ok().as_ref() != Some(&request.desired_snapshot) {
                    self.save_state = WorkspacePersistenceState::OutcomeUnknown {
                        request: Box::new(request),
                    };
                    return Err(AppError::outcome_unknown(
                        "工作区保存回执与提交意图不一致，请先核对磁盘",
                    ));
                }
                self.base_document = document;
                self.base_revision = WorkspaceSessionExpectedRevision::Revision(revision);
                self.base_snapshot = request.desired_snapshot;
                self.clean_working_snapshot = request.source_snapshot;
                self.refresh_save_state();
            }
            WorkspaceSessionSaveOutcome::Conflict { latest } => {
                self.save_state = WorkspacePersistenceState::Conflict {
                    latest: Box::new(latest),
                };
            }
            WorkspaceSessionSaveOutcome::OutcomeUnknown => {
                self.save_state = WorkspacePersistenceState::OutcomeUnknown {
                    request: Box::new(request),
                };
            }
        }
        Ok(())
    }

    /// If it fails, the cancel operation will only restore the dirty state. For submissions that are unknown, it is necessary to call resolve_unknown_readback.
    pub fn finish_save_failure(&mut self, request_id: &str) -> AppResult<()> {
        let active = self
            .in_flight_save
            .as_ref()
            .is_some_and(|request| request.request_id == request_id);
        if !active {
            return Err(AppError::conflict("工作区保存回执已过期"));
        }
        self.in_flight_save = None;
        self.save_state = WorkspacePersistenceState::Failed;
        Ok(())
    }

    /// After submission, a read-back of the desired data is performed explicitly. It is confirmed that only the disk baseline is updated, without replacing the complete running state in the interface.
    pub fn resolve_unknown_readback(&mut self, latest: WorkspaceSessionLoad) -> AppResult<()> {
        let WorkspacePersistenceState::OutcomeUnknown { request } = &self.save_state else {
            return Err(AppError::conflict("当前没有待确认的工作区提交结果"));
        };
        let request = request.as_ref().clone();
        match &latest {
            WorkspaceSessionLoad::Loaded { document, revision } => {
                let latest_snapshot = document.workspace_snapshot()?;
                if latest_snapshot == request.desired_snapshot {
                    self.adopt_baseline(
                        document.clone(),
                        WorkspaceSessionExpectedRevision::Revision(revision.clone()),
                        latest_snapshot.clone(),
                    );
                    self.clean_working_snapshot = request.source_snapshot.clone();
                    self.refresh_save_state();
                    return Ok(());
                }
                if latest_snapshot == request.base_snapshot {
                    self.adopt_baseline(
                        document.clone(),
                        WorkspaceSessionExpectedRevision::Revision(revision.clone()),
                        latest_snapshot.clone(),
                    );
                    self.clean_working_snapshot = latest_snapshot;
                    self.save_state = WorkspacePersistenceState::ReadbackConfirmedUncommitted {
                        latest: Box::new(latest),
                    };
                    return Ok(());
                }
            }
            WorkspaceSessionLoad::Missing
                if request.expected_revision == WorkspaceSessionExpectedRevision::Missing =>
            {
                self.save_state = WorkspacePersistenceState::ReadbackConfirmedUncommitted {
                    latest: Box::new(latest),
                };
                return Ok(());
            }
            _ => {}
        }
        self.save_state = WorkspacePersistenceState::Conflict {
            latest: Box::new(latest),
        };
        Ok(())
    }

    /// After the external file is repaired or changes again, only the conflicting evidence will be updated. The current snapshot will not be replaced, and the write access to the gate will not be revoked without permission.
    ///
    /// @author kongweiguang
    pub(crate) fn refresh_conflicting_readback(
        &mut self,
        latest: WorkspaceSessionLoad,
    ) -> AppResult<()> {
        if !matches!(&self.save_state, WorkspacePersistenceState::Conflict { .. }) {
            return Err(AppError::conflict("当前没有待核对的工作区冲突"));
        }
        if let WorkspaceSessionLoad::Loaded { document, .. } = &latest {
            document.workspace_snapshot()?;
        }
        self.save_state = WorkspacePersistenceState::Conflict {
            latest: Box::new(latest),
        };
        Ok(())
    }

    /// When a user confirms a coverage conflict, using the latest revision as the CAS baseline still does not bypass the concurrent race condition check.
    pub fn confirm_overwrite_latest(&mut self) -> AppResult<()> {
        let latest = match &self.save_state {
            WorkspacePersistenceState::Conflict { latest }
            | WorkspacePersistenceState::ReadbackConfirmedUncommitted { latest } => {
                latest.as_ref().clone()
            }
            _ => return Err(AppError::conflict("没有可确认覆盖的工作区冲突")),
        };
        let (document, revision) = match latest {
            WorkspaceSessionLoad::Loaded { document, revision } => (
                document,
                WorkspaceSessionExpectedRevision::Revision(revision),
            ),
            WorkspaceSessionLoad::Missing => (
                WorkspaceSessionDocument::empty_v3(),
                WorkspaceSessionExpectedRevision::Missing,
            ),
            _ => return Err(AppError::conflict("最新工作区不可安全覆盖，请先重新载入")),
        };
        let latest_snapshot = document.workspace_snapshot()?;
        self.adopt_baseline(document, revision, latest_snapshot.clone());
        self.clean_working_snapshot = latest_snapshot;
        self.refresh_save_state();
        Ok(())
    }

    /// The user explicitly cancels the current changes and redefines the entire snapshot to be valid. Unknown fields are not brought back to the disk from the old baseline.
    pub fn reload_latest(&mut self) -> AppResult<()> {
        let latest = match &self.save_state {
            WorkspacePersistenceState::Conflict { latest }
            | WorkspacePersistenceState::ReadbackConfirmedUncommitted { latest } => {
                latest.as_ref().clone()
            }
            _ => return Err(AppError::conflict("没有可重载的工作区冲突")),
        };
        let (document, revision) = match latest {
            WorkspaceSessionLoad::Loaded { document, revision } => (
                document,
                WorkspaceSessionExpectedRevision::Revision(revision),
            ),
            WorkspaceSessionLoad::Missing => (
                WorkspaceSessionDocument::empty_v3(),
                WorkspaceSessionExpectedRevision::Missing,
            ),
            _ => return Err(AppError::conflict("最新工作区没有可恢复的 v3 快照")),
        };
        let snapshot = document.workspace_snapshot()?;
        self.adopt_baseline(document, revision, snapshot.clone());
        self.snapshot = snapshot.clone();
        self.clean_working_snapshot = snapshot.clone();
        self.restore_status = initial_restore_status(&snapshot);
        self.pending_resource = None;
        self.generation = self.generation.wrapping_add(1);
        self.save_state = WorkspacePersistenceState::Clean;
        Ok(())
    }

    /// After confirming that the read-back has been completed without being submitted, it is explicitly allowed for the user to initiate the next CAS operation. No automatic retries will occur at the OutcomeUnknown branch.
    pub fn retry_after_readback(&mut self) -> AppResult<()> {
        if !matches!(
            &self.save_state,
            WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
        ) {
            return Err(AppError::conflict("尚未完成未知提交的回读确认"));
        }
        self.refresh_save_state();
        Ok(())
    }

    /// Reset the CAS baseline based on the latest confirmed documentation. The current state of the system can be preserved, allowing for explicit overrides if necessary.
    fn adopt_baseline(
        &mut self,
        document: WorkspaceSessionDocument,
        revision: WorkspaceSessionExpectedRevision,
        snapshot: WorkspaceSessionSnapshot,
    ) {
        self.base_document = document;
        self.base_revision = revision;
        self.base_snapshot = snapshot;
    }

    /// When the user selects the Tab button, both selectedMachine and the current terminal focus will be synchronized. For file-related tabs, the focus is not retained after the tab is closed.
    fn activate_tab(&mut self, tab_id: &TabId) -> AppResult<WorkspaceControllerEffect> {
        let tab = self
            .snapshot
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
            .cloned()
            .ok_or_else(|| AppError::not_found("工作区标签不存在"))?;
        let old = (
            self.snapshot.active_tab_id.clone(),
            self.snapshot.focused_pane_id.clone(),
            self.snapshot.selected_machine_id.clone(),
        );
        self.select_tab(&tab);
        self.changed_if_selection_differs(old)
    }

    /// When a user focuses on the pane, it selects both the tab and the machine at the same time, preventing the tab/pane/destination from pointing to different sessions.
    fn activate_pane(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
    ) -> AppResult<WorkspaceControllerEffect> {
        let tab = self.terminal_tab(tab_id)?.clone();
        let layout = tab
            .terminal_layout()
            .ok_or_else(|| AppError::invalid("非终端标签没有可聚焦的 pane"))?;
        if !layout.contains_pane(pane_id) {
            return Err(AppError::not_found("终端 pane 不属于当前标签"));
        }
        let pane = self.pane(pane_id)?.clone();
        let old = (
            self.snapshot.active_tab_id.clone(),
            self.snapshot.focused_pane_id.clone(),
            self.snapshot.selected_machine_id.clone(),
        );
        self.snapshot.active_tab_id = Some(tab_id.clone());
        self.snapshot.focused_pane_id = Some(pane_id.clone());
        self.snapshot.selected_machine_id = Some(pane.machine_id);
        self.changed_if_selection_differs(old)
    }

    /// For the same target split pane, prioritize freezing the real-time directory provided by the
    /// Root. Only the new pane should be changed; the source parameters should not be corrupted,
    /// and cross-host replication should be avoided. If the directory is not found, use the saved
    /// parameters. If it fails, continue using the same candidate without rereading the source.
    ///
    /// @author kongweiguang
    pub fn begin_split(
        &mut self,
        tab_id: &TabId,
        source_pane_id: &PaneId,
        direction: SplitDirection,
        before: bool,
        current_cwd: Option<&str>,
    ) -> AppResult<WorkspaceControllerEffect> {
        self.ensure_no_pending_resource()?;
        let tab = self.terminal_tab(tab_id)?.clone();
        let layout = tab
            .terminal_layout()
            .ok_or_else(|| AppError::invalid("非终端标签不支持分屏"))?;
        let mut source = self.pane(source_pane_id)?.clone();
        if !layout.contains_pane(source_pane_id) {
            return Err(AppError::not_found("终端 pane 不属于当前标签"));
        }
        if !matches!(
            source.target.as_ref(),
            Some(
                WorkspaceTargetRef::Local { .. }
                    | WorkspaceTargetRef::Ssh { .. }
                    | WorkspaceTargetRef::Telnet { .. }
                    | WorkspaceTargetRef::Serial { .. }
                    | WorkspaceTargetRef::DockerContainer { .. }
            )
        ) {
            return Err(AppError::unsupported("当前 pane 目标不可用于创建分屏"));
        }
        if matches!(
            source.target.as_ref(),
            Some(WorkspaceTargetRef::Local { .. } | WorkspaceTargetRef::Ssh { .. })
        ) && let Some(directory) = current_cwd.filter(|directory| !directory.is_empty())
        {
            source.current_cwd = Some(directory.to_owned());
        }
        self.begin_split_with_pane(tab_id, source_pane_id, source, direction, before, None)
    }

    /// The split pane target must be explicitly confirmed by the Root; only local Profiles or terminal hosts that can be unambiguously resolved by the current restore pipeline are accepted.
    ///
    /// @author kongweiguang
    pub fn begin_split_for_target(
        &mut self,
        tab_id: &TabId,
        source_pane_id: &PaneId,
        target: WorkspaceTargetRef,
        title: String,
        direction: SplitDirection,
        before: bool,
    ) -> AppResult<WorkspaceControllerEffect> {
        self.ensure_no_pending_resource()?;
        let tab = self.terminal_tab(tab_id)?.clone();
        let layout = tab
            .terminal_layout()
            .ok_or_else(|| AppError::invalid("非终端标签不支持分屏"))?;
        if !layout.contains_pane(source_pane_id) {
            return Err(AppError::not_found("终端 pane 不属于当前标签"));
        }
        let source = self.pane(source_pane_id)?.clone();
        let pane = Self::pane_for_explicit_split_target(source, target, title)?;
        self.begin_split_with_pane(tab_id, source_pane_id, pane, direction, before, None)
    }

    /// The multi-target split pane continues to use the same CreatePane ACK. The new pane acts as a
    /// sibling panel of the existing split pane in the same direction, thereby avoiding the issue
    /// of repeatedly dividing the source data, which could result in the subsequent panes becoming
    /// narrower and narrower.
    ///
    /// `insert_neighbor` is determined by the Root based on the batch positions. When the target is
    /// already located to the right of the source, the most recently created pane is used, ensuring
    /// that the visual order matches the selection order. If no reusable split can be found, the
    /// system automatically reverts to the standard binary division method.
    ///
    /// @author kongweiguang
    pub fn append_split_for_target(
        &mut self,
        tab_id: &TabId,
        source_pane_id: &PaneId,
        insertion: WorkspaceSplitInsertion,
    ) -> AppResult<WorkspaceControllerEffect> {
        self.ensure_no_pending_resource()?;
        let WorkspaceSplitInsertion {
            neighbor_pane_id,
            target,
            title,
            direction,
            before,
        } = insertion;
        let tab = self.terminal_tab(tab_id)?.clone();
        let layout = tab
            .terminal_layout()
            .ok_or_else(|| AppError::invalid("非终端标签不支持分屏"))?;
        if !layout.contains_pane(source_pane_id) {
            return Err(AppError::not_found("终端 pane 不属于当前标签"));
        }
        if !layout.contains_pane(&neighbor_pane_id) {
            return Err(AppError::not_found("分屏插入位置已不在当前标签"));
        }
        let source = self.pane(source_pane_id)?.clone();
        let pane = Self::pane_for_explicit_split_target(source, target, title)?;
        self.begin_split_with_pane(
            tab_id,
            source_pane_id,
            pane,
            direction,
            before,
            Some(&neighbor_pane_id),
        )
    }

    /// Both split pane layouts share the same stable ID, layout candidates, and CreatePane ACK gateways, avoiding duplicate resource state machines.
    ///
    /// @author kongweiguang
    fn begin_split_with_pane(
        &mut self,
        tab_id: &TabId,
        source_pane_id: &PaneId,
        mut new_pane: WorkspaceSessionPane,
        direction: SplitDirection,
        before: bool,
        insert_neighbor: Option<&PaneId>,
    ) -> AppResult<WorkspaceControllerEffect> {
        let tab = self.terminal_tab(tab_id)?.clone();
        let layout = tab
            .terminal_layout()
            .ok_or_else(|| AppError::invalid("非终端标签不支持分屏"))?;
        if !layout.contains_pane(source_pane_id) {
            return Err(AppError::not_found("终端 pane 不属于当前标签"));
        }
        if let Some(neighbor) = insert_neighbor
            && !layout.contains_pane(neighbor)
        {
            return Err(AppError::not_found("分屏插入位置已不在当前标签"));
        }
        let new_pane_id = PaneId::new();
        let next_layout = match insert_neighbor {
            Some(neighbor) => {
                // When a parent split in the same direction already exists, the sibling splits will be tiled while maintaining the aspect ratio. Otherwise, it will revert to the standard two-part split, maintaining the same layout as when the split pane is clicked.
                match self.workspace_service().add_sibling_pane(
                    layout,
                    neighbor,
                    new_pane_id.clone(),
                    direction,
                    before,
                )? {
                    Some(next) => next,
                    None => self.workspace_service().split_pane(
                        layout,
                        neighbor,
                        new_pane_id.clone(),
                        direction,
                        format!("split-{}", uuid::Uuid::new_v4()),
                        before,
                    )?,
                }
            }
            None => self.workspace_service().split_pane(
                layout,
                source_pane_id,
                new_pane_id.clone(),
                direction,
                format!("split-{}", uuid::Uuid::new_v4()),
                before,
            )?,
        };
        let mut candidate = self.snapshot.clone();
        let Some(WorkspaceSessionTab::Terminal { layout, .. }) = candidate
            .terminal_tabs
            .iter_mut()
            .find(|tab| tab.id() == tab_id)
        else {
            return Err(AppError::not_found("终端标签不存在"));
        };
        *layout = next_layout;
        new_pane.id = new_pane_id.clone();
        new_pane.status = WorkspaceMachineStatus::Offline;
        new_pane.latency_ms = None;
        new_pane.tmux_binding = None;
        new_pane.output_history = None;
        candidate.terminal_panes.push(new_pane.clone());
        candidate.active_tab_id = Some(tab_id.clone());
        candidate.focused_pane_id = Some(new_pane_id);
        candidate.selected_machine_id = Some(new_pane.machine_id.clone());
        let operation = WorkspaceResourceOperation::CreatePane {
            operation_id: uuid::Uuid::new_v4().to_string(),
            tab_id: tab_id.clone(),
            source_pane_id: source_pane_id.clone(),
            pane: Box::new(new_pane),
        };
        self.pending_resource = Some(PendingResourceChange {
            operation: operation.clone(),
            candidate,
            failed: None,
        });
        Ok(WorkspaceControllerEffect::ResourceOperation(operation))
    }

    /// The new target should not use the same shell, CWD, TMUX, or output format as the old one. This helps prevent the transmission of outdated connection parameters to another host.
    ///
    /// @author kongweiguang
    fn pane_for_explicit_split_target(
        mut pane: WorkspaceSessionPane,
        target: WorkspaceTargetRef,
        title: String,
    ) -> AppResult<WorkspaceSessionPane> {
        let (machine_id, mode, remote_host_id, profile_id, local_machine_scope) = match &target {
            WorkspaceTargetRef::Local {
                profile_id: Some(profile_id),
            } if !profile_id.trim().is_empty() => (
                "machine-local".to_owned(),
                WorkspacePaneMode::Local,
                None,
                Some(profile_id.clone()),
                Some(WorkspaceLocalMachineScope::Sidebar),
            ),
            WorkspaceTargetRef::Ssh { host_id } => (
                host_id.as_str().to_owned(),
                WorkspacePaneMode::Ssh,
                Some(host_id.clone()),
                None,
                None,
            ),
            WorkspaceTargetRef::Telnet { host_id } => (
                host_id.as_str().to_owned(),
                WorkspacePaneMode::Telnet,
                Some(host_id.clone()),
                None,
                None,
            ),
            WorkspaceTargetRef::Serial { host_id } => (
                host_id.as_str().to_owned(),
                WorkspacePaneMode::Serial,
                Some(host_id.clone()),
                None,
                None,
            ),
            _ => {
                return Err(AppError::unsupported(
                    "分屏目标必须是本地 Profile、SSH、Telnet 或 Serial 主机",
                ));
            }
        };
        pane.title = if title.trim().is_empty() {
            "Terminal".to_owned()
        } else {
            title
        };
        pane.machine_id = machine_id;
        pane.mode = mode;
        pane.target = Some(target);
        pane.remote_host_id = remote_host_id;
        pane.container_id = None;
        pane.profile_id = profile_id;
        pane.shell = None;
        pane.args = None;
        pane.cwd = None;
        pane.current_cwd = None;
        pane.env = None;
        pane.remote_command = None;
        pane.tmux_binding = None;
        pane.prompt.clear();
        pane.status = WorkspaceMachineStatus::Offline;
        pane.latency_ms = None;
        pane.local_machine_scope = local_machine_scope;
        pane.output_history = None;
        Ok(pane)
    }

    /// To close a tag candidate, all related panes/target references must be removed first. This operation will only be performed after the Root releases the resources associated with that tab.
    fn begin_close_tab(&mut self, tab_id: &TabId) -> AppResult<WorkspaceControllerEffect> {
        let index = self
            .snapshot
            .terminal_tabs
            .iter()
            .position(|tab| tab.id() == tab_id)
            .ok_or_else(|| AppError::not_found("工作区标签不存在"))?;
        let tab = self.snapshot.terminal_tabs[index].clone();
        let pane_ids = tab
            .terminal_layout()
            .map(TerminalLayoutNode::pane_ids)
            .unwrap_or_default();
        let closed_group_id = tab.tab_group_id().cloned();
        let mut candidate = self.snapshot.clone();
        remove_tab_from_snapshot(&mut candidate, index);
        prune_empty_tab_group(&mut candidate, closed_group_id.as_ref());
        let operation = WorkspaceResourceOperation::CloseTab {
            operation_id: uuid::Uuid::new_v4().to_string(),
            tab_id: tab_id.clone(),
            tab: Box::new(tab),
            pane_ids,
        };
        self.pending_resource = Some(PendingResourceChange {
            operation: operation.clone(),
            candidate,
            failed: None,
        });
        Ok(WorkspaceControllerEffect::ResourceOperation(operation))
    }

    /// To close a panel, first verify it using the domain layout criteria. For the last panel, it is necessary to close the entire terminal tab.
    fn begin_close_pane(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
    ) -> AppResult<WorkspaceControllerEffect> {
        let tab = self.terminal_tab(tab_id)?.clone();
        let layout = tab
            .terminal_layout()
            .ok_or_else(|| AppError::invalid("非终端标签没有 pane"))?;
        if !layout.contains_pane(pane_id) {
            return Err(AppError::not_found("终端 pane 不属于当前标签"));
        }
        let candidate_layout = self.workspace_service().close_pane(layout, pane_id)?;
        let Some(candidate_layout) = candidate_layout else {
            return self.begin_close_tab(tab_id);
        };
        let mut candidate = self.snapshot.clone();
        let Some(WorkspaceSessionTab::Terminal { layout, .. }) = candidate
            .terminal_tabs
            .iter_mut()
            .find(|tab| tab.id() == tab_id)
        else {
            return Err(AppError::not_found("终端标签不存在"));
        };
        *layout = candidate_layout;
        candidate.terminal_panes.retain(|pane| &pane.id != pane_id);
        if candidate.focused_pane_id.as_ref() == Some(pane_id) {
            candidate.focused_pane_id = layout.pane_ids().first().cloned();
            candidate.active_tab_id = Some(tab_id.clone());
            if let Some(focused) = candidate.focused_pane_id.as_ref()
                && let Some(pane) = candidate
                    .terminal_panes
                    .iter()
                    .find(|pane| &pane.id == focused)
            {
                candidate.selected_machine_id = Some(pane.machine_id.clone());
            }
        }
        let operation = WorkspaceResourceOperation::ClosePane {
            operation_id: uuid::Uuid::new_v4().to_string(),
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
        self.pending_resource = Some(PendingResourceChange {
            operation: operation.clone(),
            candidate,
            failed: None,
        });
        Ok(WorkspaceControllerEffect::ResourceOperation(operation))
    }

    /// The rearranged target index refers to the global array index after the movement is completed. The v3 array remains as the sole source of order determination.
    fn reorder_tab(
        &mut self,
        tab_id: &TabId,
        target_index: usize,
    ) -> AppResult<WorkspaceControllerEffect> {
        let ordered_indices = ordered_tab_indices(&self.snapshot);
        let Some(current_index) = ordered_indices
            .iter()
            .position(|index| self.snapshot.terminal_tabs[*index].id() == tab_id)
        else {
            return Err(AppError::not_found("工作区标签不存在"));
        };
        let mut candidate = self.snapshot.clone();
        let mut ordered_tabs = ordered_indices
            .into_iter()
            .map(|index| candidate.terminal_tabs[index].clone())
            .collect::<Vec<_>>();
        let tab = ordered_tabs.remove(current_index);
        let destination = target_index.min(ordered_tabs.len());
        if current_index == destination {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }
        ordered_tabs.insert(destination, tab);
        candidate.terminal_tabs = ordered_tabs;
        self.commit_local_change(candidate)
    }

    /// By swapping adjacent members based on the stable TabId and capture group ID, we can avoid
    /// delays in menu operations. This approach applies the necessary actions to the new target
    /// without affecting the active/focused state, PaneId, SessionId, or Agent target. Only the
    /// persistent label order is changed, while other aspects remain unchanged.
    ///
    /// @author kongweiguang
    fn move_tab_within_group(
        &mut self,
        tab_id: &TabId,
        raw_group_id: &str,
        direction: GroupTabMoveDirection,
    ) -> AppResult<WorkspaceControllerEffect> {
        let group_id = WorkspaceTabGroupId::parse(raw_group_id)?;
        if !self.snapshot.tab_groups.contains_key(&group_id) {
            return Err(AppError::not_found("工作区标签组不存在"));
        }
        let ordered_indices = ordered_tab_indices(&self.snapshot);
        let Some(source_index) = ordered_indices
            .iter()
            .copied()
            .find(|index| self.snapshot.terminal_tabs[*index].id() == tab_id)
        else {
            return Err(AppError::not_found("工作区标签不存在"));
        };
        if self.snapshot.terminal_tabs[source_index].tab_group_id() != Some(&group_id) {
            return Err(AppError::conflict("标签已不属于原分组，请重新打开菜单"));
        }

        let group_indices = ordered_indices
            .into_iter()
            .filter(|index| self.snapshot.terminal_tabs[*index].tab_group_id() == Some(&group_id))
            .collect::<Vec<_>>();
        let Some(position) = group_indices
            .iter()
            .position(|index| *index == source_index)
        else {
            return Err(AppError::not_found("组内标签已不存在"));
        };
        let target_position = match direction {
            GroupTabMoveDirection::Earlier => position.checked_sub(1),
            GroupTabMoveDirection::Later => group_indices.get(position + 1).map(|_| position + 1),
        };
        let Some(target_position) = target_position else {
            return Ok(WorkspaceControllerEffect::Unchanged);
        };
        let target_index = group_indices[target_position];
        let mut candidate = self.snapshot.clone();
        candidate.terminal_tabs.swap(source_index, target_index);
        self.commit_local_change(candidate)
    }

    /// Reorganize according to the stable target identity and explicit pre- and post-drop points.
    /// After removing the source tag, re-parse the target to avoid old index offsets. During
    /// cross-group operations, inherit the target's affiliation and only clean up the source group
    /// that has lost its last member. Do not affect the session resources held by the active
    /// selection or Root.
    ///
    /// @author kongweiguang
    fn drop_tab_on_tab(
        &mut self,
        tab_id: &TabId,
        target_tab_id: &TabId,
        placement: TabDropPlacement,
    ) -> AppResult<WorkspaceControllerEffect> {
        if tab_id == target_tab_id {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }

        let ordered_indices = ordered_tab_indices(&self.snapshot);
        let Some(source_index) = ordered_indices
            .iter()
            .position(|index| self.snapshot.terminal_tabs[*index].id() == tab_id)
        else {
            return Err(AppError::not_found("工作区拖放源标签不存在"));
        };
        let Some(target_index) = ordered_indices
            .iter()
            .position(|index| self.snapshot.terminal_tabs[*index].id() == target_tab_id)
        else {
            return Err(AppError::not_found("工作区拖放目标标签不存在"));
        };

        let source_group_id = self.snapshot.terminal_tabs[ordered_indices[source_index]]
            .tab_group_id()
            .cloned();
        let target_group_id = self.snapshot.terminal_tabs[ordered_indices[target_index]]
            .tab_group_id()
            .cloned();
        if target_group_id
            .as_ref()
            .is_some_and(|group_id| !self.snapshot.tab_groups.contains_key(group_id))
        {
            return Err(AppError::not_found("工作区拖放目标分组不存在"));
        }

        let mut candidate = self.snapshot.clone();
        let mut ordered_tabs = ordered_indices
            .into_iter()
            .map(|index| candidate.terminal_tabs[index].clone())
            .collect::<Vec<_>>();
        let mut source_tab = ordered_tabs.remove(source_index);
        let Some(current_target_index) = ordered_tabs
            .iter()
            .position(|tab| tab.id() == target_tab_id)
        else {
            return Err(AppError::not_found("工作区拖放目标标签已失效"));
        };

        set_tab_group(&mut source_tab, target_group_id.clone());
        let destination = match placement {
            TabDropPlacement::Before => current_target_index,
            TabDropPlacement::After => current_target_index + 1,
        };
        ordered_tabs.insert(destination, source_tab);
        candidate.terminal_tabs = ordered_tabs;

        if Some(&source_group_id) != Some(&target_group_id) {
            prune_empty_tab_group(&mut candidate, source_group_id.as_ref());
        }

        self.commit_local_change(candidate)
    }

    /// Move the tag atoms to the end of the ungrouped area; reconstruct the snapshot based on the
    /// projection order, only reorganizing the ownership and order. Ungrouped sources at the end
    /// are considered unchanged, and empty source groups are cleared when the last member leaves
    /// them; resources and selected identities remain with their original snapshot values.
    ///
    /// @author kongweiguang
    fn move_tab_to_ungrouped_end(
        &mut self,
        tab_id: &TabId,
    ) -> AppResult<WorkspaceControllerEffect> {
        let ordered_indices = ordered_tab_indices(&self.snapshot);
        let Some(source_position) = ordered_indices
            .iter()
            .position(|index| self.snapshot.terminal_tabs[*index].id() == tab_id)
        else {
            return Err(AppError::not_found("工作区末尾拖放源标签不存在"));
        };
        let source_index = ordered_indices[source_position];
        let source_group_id = self.snapshot.terminal_tabs[source_index]
            .tab_group_id()
            .cloned();
        if source_group_id.is_none() && source_position + 1 == ordered_indices.len() {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }

        let mut candidate = self.snapshot.clone();
        let mut ordered_tabs = ordered_indices
            .into_iter()
            .map(|index| candidate.terminal_tabs[index].clone())
            .collect::<Vec<_>>();
        let mut source_tab = ordered_tabs.remove(source_position);
        set_tab_group(&mut source_tab, None);
        ordered_tabs.push(source_tab);
        candidate.terminal_tabs = ordered_tabs;
        prune_empty_tab_group(&mut candidate, source_group_id.as_ref());

        self.commit_local_change(candidate)
    }

    /// When moving into a target group, add the source group's tags at the end of the target group
    /// (to prevent the target group from having an inverted structure). When leaving a group, try
    /// to exit as close to the edge of the group as possible, maintaining continuity. Once the
    /// original group becomes empty, it can be cleared together, to avoid leaving any empty groups
    /// in the menu structure.
    ///
    /// @author kongweiguang
    fn move_tab_to_group(
        &mut self,
        tab_id: &TabId,
        raw_group_id: Option<&str>,
    ) -> AppResult<WorkspaceControllerEffect> {
        let group_id = raw_group_id.map(WorkspaceTabGroupId::parse).transpose()?;
        if group_id
            .as_ref()
            .is_some_and(|group_id| !self.snapshot.tab_groups.contains_key(group_id))
        {
            return Err(AppError::not_found("工作区标签组不存在"));
        }
        let ordered_indices = ordered_tab_indices(&self.snapshot);
        let Some(source_position) = ordered_indices
            .iter()
            .position(|index| self.snapshot.terminal_tabs[*index].id() == tab_id)
        else {
            return Err(AppError::not_found("工作区标签不存在"));
        };
        let source_index = ordered_indices[source_position];
        let previous_group_id = self.snapshot.terminal_tabs[source_index]
            .tab_group_id()
            .cloned();
        if previous_group_id == group_id {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }
        let mut candidate = self.snapshot.clone();
        let mut ordered_tabs = ordered_indices
            .into_iter()
            .map(|index| candidate.terminal_tabs[index].clone())
            .collect::<Vec<_>>();
        let mut source_tab = ordered_tabs.remove(source_position);
        set_tab_group(&mut source_tab, group_id.clone());
        let insert_at = if let Some(target_group_id) = &group_id {
            ordered_tabs
                .iter()
                .rposition(|tab| tab.tab_group_id() == Some(target_group_id))
                .map(|last_member| last_member + 1)
                .unwrap_or(source_position.min(ordered_tabs.len()))
        } else {
            source_position.min(ordered_tabs.len())
        };
        ordered_tabs.insert(insert_at, source_tab);
        candidate.terminal_tabs = ordered_tabs;
        normalize_contiguous_tab_order(&mut candidate);
        prune_empty_tab_group(&mut candidate, previous_group_id.as_ref());
        self.commit_local_change(candidate)
    }

    /// The new group is created in place of the original tag, and automatically selects high-purity preset colors for coloring. If the original group becomes empty as a result, it will also be removed accordingly.
    ///
    /// @author kongweiguang
    fn create_tab_group_for_tab(
        &mut self,
        tab_id: &TabId,
        raw_title: &str,
    ) -> AppResult<WorkspaceControllerEffect> {
        let title = validate_workspace_title(raw_title)?;
        let Some(source_index) = self
            .snapshot
            .terminal_tabs
            .iter()
            .position(|tab| tab.id() == tab_id)
        else {
            return Err(AppError::not_found("创建分组的标签已不存在"));
        };
        ensure_unique_group_title(&self.snapshot, &title, None)?;
        let group_id = loop {
            let candidate = format!("group-{}", uuid::Uuid::new_v4());
            let parsed = WorkspaceTabGroupId::parse(&candidate)
                .map_err(|_| AppError::invalid("无法生成工作区分组 ID"))?;
            if !self.snapshot.tab_groups.contains_key(&parsed) {
                break parsed;
            }
        };
        let previous_group_id = self.snapshot.terminal_tabs[source_index]
            .tab_group_id()
            .cloned();
        let auto_color = next_auto_tab_group_color(&self.snapshot.tab_groups);
        let mut candidate = self.snapshot.clone();
        candidate.tab_groups.insert(
            group_id.clone(),
            WorkspaceTabGroup {
                title,
                color: Some(auto_color),
                collapsed: false,
            },
        );
        set_tab_group(&mut candidate.terminal_tabs[source_index], Some(group_id));
        normalize_contiguous_tab_order(&mut candidate);
        prune_empty_tab_group(&mut candidate, previous_group_id.as_ref());
        self.commit_local_change(candidate)
    }

    /// The renaming of tags only applies to the v3 known title field. Groups, layouts, and other types of exclusive metadata remain unchanged.
    fn rename_tab(
        &mut self,
        tab_id: &TabId,
        raw_title: &str,
    ) -> AppResult<WorkspaceControllerEffect> {
        let title = validate_workspace_title(raw_title)?;
        let Some(tab) = self
            .snapshot
            .terminal_tabs
            .iter_mut()
            .find(|tab| tab.id() == tab_id)
        else {
            return Err(AppError::not_found("工作区标签不存在"));
        };
        if tab.title() == title {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }
        set_tab_title(tab, title);
        self.mark_changed();
        Ok(WorkspaceControllerEffect::Changed {
            generation: self.generation,
        })
    }

    /// The group’s name will follow the same unique naming conventions, while retaining its colors, fold status, and all original fields from version V3.
    fn rename_tab_group(
        &mut self,
        raw_group_id: &str,
        raw_title: &str,
    ) -> AppResult<WorkspaceControllerEffect> {
        let group_id = WorkspaceTabGroupId::parse(raw_group_id)?;
        let title = validate_workspace_title(raw_title)?;
        ensure_unique_group_title(&self.snapshot, &title, Some(&group_id))?;
        let group = self
            .snapshot
            .tab_groups
            .get_mut(&group_id)
            .ok_or_else(|| AppError::not_found("工作区标签组不存在"))?;
        if group.title == title {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }
        group.title = title;
        self.mark_changed();
        Ok(WorkspaceControllerEffect::Changed {
            generation: self.generation,
        })
    }

    /// The color is only updated in cases where it is explicitly selected. For custom colors, the value is uniformly set to `#rrggbb` (in lowercase). Renaming of colors does not result in the elimination of unknown colors.
    ///
    /// @author kongweiguang
    fn set_tab_group_color(
        &mut self,
        raw_group_id: &str,
        color: Option<WorkspaceTabGroupColor>,
    ) -> AppResult<WorkspaceControllerEffect> {
        let group_id = WorkspaceTabGroupId::parse(raw_group_id)?;
        let normalized_color = match color {
            Some(WorkspaceTabGroupColor::Custom(raw)) => Some(
                WorkspaceTabGroupColor::parse_custom_hex(&raw)
                    .ok_or_else(|| AppError::invalid("无效的分组自定义颜色，需为 #RRGGBB"))?,
            ),
            other => other,
        };
        let group = self
            .snapshot
            .tab_groups
            .get_mut(&group_id)
            .ok_or_else(|| AppError::not_found("工作区标签组不存在"))?;
        if group.color == normalized_color {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }
        group.color = normalized_color;
        self.mark_changed();
        Ok(WorkspaceControllerEffect::Changed {
            generation: self.generation,
        })
    }

    /// The folded state belongs to the existing v3 fields. View updates do not re-create tag or session resources.
    fn set_tab_group_collapsed(
        &mut self,
        raw_group_id: &str,
        collapsed: bool,
    ) -> AppResult<WorkspaceControllerEffect> {
        let group_id = WorkspaceTabGroupId::parse(raw_group_id)?;
        let group = self
            .snapshot
            .tab_groups
            .get_mut(&group_id)
            .ok_or_else(|| AppError::not_found("工作区标签组不存在"))?;
        if group.collapsed == collapsed {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }
        group.collapsed = collapsed;
        self.mark_changed();
        Ok(WorkspaceControllerEffect::Changed {
            generation: self.generation,
        })
    }

    /// The groups are arranged in a hierarchical order, with the surrounding common labels and other groups maintaining their relative positions. Only those empty groups are moved, while the order of their members remains unchanged.
    ///
    /// @author kongweiguang
    fn move_tab_group(
        &mut self,
        raw_group_id: &str,
        raw_before_group_id: Option<&str>,
    ) -> AppResult<WorkspaceControllerEffect> {
        let group_id = WorkspaceTabGroupId::parse(raw_group_id)?;
        let mut blocks = ordered_tab_blocks(&self.snapshot);
        let Some(source_block_index) = blocks.iter().position(
            |block| matches!(block, TabBarBlock::Group { group_id: id, .. } if id == &group_id),
        ) else {
            return Err(AppError::not_found("工作区标签组不存在"));
        };
        let before_group_id = raw_before_group_id
            .map(WorkspaceTabGroupId::parse)
            .transpose()?;
        if before_group_id.as_ref() == Some(&group_id) {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }
        if let Some(before) = &before_group_id
            && !self.snapshot.tab_groups.contains_key(before)
        {
            return Err(AppError::not_found("目标标签组不存在"));
        }

        let original_order = flatten_tab_blocks(&blocks);
        let source_block = blocks.remove(source_block_index);
        let destination = match &before_group_id {
            Some(before) => blocks
                .iter()
                .position(|block| {
                    matches!(block, TabBarBlock::Group { group_id: id, .. } if id == before)
                })
                .ok_or_else(|| AppError::conflict("空标签组没有可持久化的重排位置"))?,
            None => blocks
                .iter()
                .rposition(|block| matches!(block, TabBarBlock::Group { .. }))
                .map(|last| last + 1)
                .unwrap_or(source_block_index),
        };
        blocks.insert(destination, source_block);
        let next_order = flatten_tab_blocks(&blocks);
        if next_order == original_order {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }
        let mut candidate = self.snapshot.clone();
        candidate.terminal_tabs = next_order
            .into_iter()
            .map(|index| candidate.terminal_tabs[index].clone())
            .collect();
        self.commit_local_change(candidate)
    }

    /// Horizontal relocation of entire groups: Allows swapping positions with adjacent regular tags or other groups, enabling rearrangement of menus/keys when necessary.
    ///
    /// @author kongweiguang
    fn move_tab_group_step(
        &mut self,
        raw_group_id: &str,
        direction: GroupTabMoveDirection,
    ) -> AppResult<WorkspaceControllerEffect> {
        let group_id = WorkspaceTabGroupId::parse(raw_group_id)?;
        let mut blocks = ordered_tab_blocks(&self.snapshot);
        let Some(source_block_index) = blocks.iter().position(
            |block| matches!(block, TabBarBlock::Group { group_id: id, .. } if id == &group_id),
        ) else {
            return Err(AppError::not_found("工作区标签组不存在"));
        };
        let target_block_index = match direction {
            GroupTabMoveDirection::Earlier => source_block_index.checked_sub(1),
            GroupTabMoveDirection::Later => {
                (source_block_index + 1 < blocks.len()).then_some(source_block_index + 1)
            }
        };
        let Some(target_block_index) = target_block_index else {
            return Ok(WorkspaceControllerEffect::Unchanged);
        };
        blocks.swap(source_block_index, target_block_index);
        let next_order = flatten_tab_blocks(&blocks);
        let mut candidate = self.snapshot.clone();
        candidate.terminal_tabs = next_order
            .into_iter()
            .map(|index| candidate.terminal_tabs[index].clone())
            .collect();
        self.commit_local_change(candidate)
    }

    /// When dragging the group head to any tag, it will be placed next to the top-level block where the target is located. If it falls on either side of a regular tag, it will be placed next to that tag; if it falls next to other group members, it will be placed alongside them.
    ///
    /// @author kongweiguang
    fn drop_group_on_tab(
        &mut self,
        raw_group_id: &str,
        target_tab_id: &TabId,
        placement: TabDropPlacement,
    ) -> AppResult<WorkspaceControllerEffect> {
        let group_id = WorkspaceTabGroupId::parse(raw_group_id)?;
        let mut blocks = ordered_tab_blocks(&self.snapshot);
        let Some(source_block_index) = blocks.iter().position(
            |block| matches!(block, TabBarBlock::Group { group_id: id, .. } if id == &group_id),
        ) else {
            return Err(AppError::not_found("工作区标签组不存在"));
        };
        let Some(target_tab_index) = self
            .snapshot
            .terminal_tabs
            .iter()
            .position(|tab| tab.id() == target_tab_id)
        else {
            return Err(AppError::not_found("工作区拖放目标标签不存在"));
        };
        if self.snapshot.terminal_tabs[target_tab_index].tab_group_id() == Some(&group_id) {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }

        let original_order = flatten_tab_blocks(&blocks);
        let source_block = blocks.remove(source_block_index);
        let Some(target_block_index) = blocks.iter().position(|block| match block {
            TabBarBlock::Ungrouped(index) => *index == target_tab_index,
            TabBarBlock::Group { indices, .. } => indices.contains(&target_tab_index),
        }) else {
            return Err(AppError::not_found("工作区拖放目标标签不存在"));
        };
        let destination = match placement {
            TabDropPlacement::Before => target_block_index,
            TabDropPlacement::After => target_block_index + 1,
        };
        blocks.insert(destination, source_block);
        let next_order = flatten_tab_blocks(&blocks);
        if next_order == original_order {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }
        let mut candidate = self.snapshot.clone();
        candidate.terminal_tabs = next_order
            .into_iter()
            .map(|index| candidate.terminal_tabs[index].clone())
            .collect();
        self.commit_local_change(candidate)
    }

    /// During the disassembly process, not only the members’ associations with the group are removed, but also all group metadata is deleted. Empty groups can also be deleted using the same explicit action.
    fn ungroup_tabs(&mut self, raw_group_id: &str) -> AppResult<WorkspaceControllerEffect> {
        let group_id = WorkspaceTabGroupId::parse(raw_group_id)?;
        if !self.snapshot.tab_groups.contains_key(&group_id) {
            return Err(AppError::not_found("工作区标签组不存在"));
        }
        for tab in &mut self.snapshot.terminal_tabs {
            if tab.tab_group_id() == Some(&group_id) {
                set_tab_group(tab, None);
            }
        }
        self.snapshot.tab_groups.remove(&group_id);
        self.mark_changed();
        Ok(WorkspaceControllerEffect::Changed {
            generation: self.generation,
        })
    }

    /// Batchly closes those targets that are rejected due to being duplicate, expired, or not meeting the requirements for activation. After that, only individual tabs need to be closed using the “CloseTab” API.
    fn begin_close_batch(
        &mut self,
        intent: WorkspaceCloseBatchIntent,
    ) -> AppResult<WorkspaceControllerEffect> {
        let targets = intent.tab_ids();
        if targets
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != targets.len()
        {
            return Err(AppError::invalid("批量关闭目标包含重复标签"));
        }
        validate_close_batch_intent(&self.snapshot, &intent)?;
        if targets.is_empty() {
            if let WorkspaceCloseBatchIntent::Group { group_id, .. } = intent {
                let parsed = WorkspaceTabGroupId::parse(&group_id)?;
                self.snapshot
                    .tab_groups
                    .remove(&parsed)
                    .ok_or_else(|| AppError::not_found("工作区标签组不存在"))?;
                self.mark_changed();
                return Ok(WorkspaceControllerEffect::Changed {
                    generation: self.generation,
                });
            }
            return Ok(WorkspaceControllerEffect::Unchanged);
        }

        let first_tab_id = targets[0].clone();
        self.close_batch = Some(PendingTabCloseBatch {
            intent,
            next_index: 0,
        });
        match self.begin_close_tab(&first_tab_id) {
            Ok(effect) => Ok(effect),
            Err(error) => {
                self.close_batch = None;
                Err(error)
            }
        }
    }

    /// The Resize function only processes direct child elements whose proportions have been specified in the layout. The instantaneous movement values of components are not directly written to the file.
    fn resize_split(
        &mut self,
        tab_id: &TabId,
        split_id: &str,
        sizes: kerminal_domain::workspace::SplitLayoutSizes,
    ) -> AppResult<WorkspaceControllerEffect> {
        let layout = self
            .terminal_tab(tab_id)?
            .terminal_layout()
            .ok_or_else(|| AppError::invalid("非终端标签没有 split"))?;
        let candidate_layout = self
            .workspace_service()
            .resize_split(layout, split_id, sizes)?;
        let mut candidate = self.snapshot.clone();
        let Some(WorkspaceSessionTab::Terminal { layout, .. }) = candidate
            .terminal_tabs
            .iter_mut()
            .find(|tab| tab.id() == tab_id)
        else {
            return Err(AppError::not_found("终端标签不存在"));
        };
        *layout = candidate_layout;
        self.commit_local_change(candidate)
    }

    /// The exchange only changes the layout leaf mapping. The session and target corresponding to the pane are still retained as originally by the Root.
    fn swap_panes(
        &mut self,
        tab_id: &TabId,
        first: &PaneId,
        second: &PaneId,
    ) -> AppResult<WorkspaceControllerEffect> {
        let layout = self
            .terminal_tab(tab_id)?
            .terminal_layout()
            .ok_or_else(|| AppError::invalid("非终端标签没有 pane"))?;
        let candidate_layout = self.workspace_service().swap_panes(layout, first, second)?;
        let mut candidate = self.snapshot.clone();
        let Some(WorkspaceSessionTab::Terminal { layout, .. }) = candidate
            .terminal_tabs
            .iter_mut()
            .find(|tab| tab.id() == tab_id)
        else {
            return Err(AppError::not_found("终端标签不存在"));
        };
        *layout = candidate_layout;
        self.commit_local_change(candidate)
    }

    /// When activating a non-terminal tag, the outdated pane focus is cleared; the actual activation of the instance is handled by the host.
    /// @author kongweiguang
    fn select_tab(&mut self, tab: &WorkspaceSessionTab) {
        self.snapshot.active_tab_id = Some(tab.id().clone());
        match tab {
            WorkspaceSessionTab::Terminal {
                layout, machine_id, ..
            } => {
                let focus = self
                    .snapshot
                    .focused_pane_id
                    .as_ref()
                    .filter(|focused| layout.contains_pane(focused))
                    .cloned()
                    .or_else(|| layout.pane_ids().first().cloned());
                self.snapshot.focused_pane_id = focus;
                self.snapshot.selected_machine_id = self
                    .snapshot
                    .focused_pane_id
                    .as_ref()
                    .and_then(|focused| {
                        self.snapshot
                            .terminal_panes
                            .iter()
                            .find(|pane| &pane.id == focused)
                    })
                    .map(|pane| pane.machine_id.clone())
                    .or_else(|| Some(machine_id.clone()));
            }
            WorkspaceSessionTab::SftpTransfer { machine_id, .. }
            | WorkspaceSessionTab::FileWorkspace { machine_id, .. }
            | WorkspaceSessionTab::WorkspaceFile { machine_id, .. } => {
                self.snapshot.focused_pane_id = None;
                self.snapshot.selected_machine_id = Some(machine_id.clone());
            }
            WorkspaceSessionTab::Extension { .. } | WorkspaceSessionTab::Unsupported { .. } => {
                self.snapshot.focused_pane_id = None;
                self.snapshot.selected_machine_id = None;
            }
        }
    }

    /// All local candidates are synchronized together. The full schema verification of the codec is performed again before any persistence occurs.
    fn commit_local_change(
        &mut self,
        candidate: WorkspaceSessionSnapshot,
    ) -> AppResult<WorkspaceControllerEffect> {
        candidate
            .validate()
            .map_err(|_| AppError::invalid("工作区变更无法通过快照验证"))?;
        if candidate == self.snapshot {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }
        self.snapshot = candidate;
        self.mark_changed();
        Ok(WorkspaceControllerEffect::Changed {
            generation: self.generation,
        })
    }

    /// The selection of fields during this process is considered a persistent change. This ensures that, after a restart, the active tags will not revert to their previous states.
    fn changed_if_selection_differs(
        &mut self,
        old: (Option<TabId>, Option<PaneId>, Option<String>),
    ) -> AppResult<WorkspaceControllerEffect> {
        if old
            == (
                self.snapshot.active_tab_id.clone(),
                self.snapshot.focused_pane_id.clone(),
                self.snapshot.selected_machine_id.clone(),
            )
        {
            return Ok(WorkspaceControllerEffect::Unchanged);
        }
        self.mark_changed();
        Ok(WorkspaceControllerEffect::Changed {
            generation: self.generation,
        })
    }

    /// Each time a local reducer change is submitted, it increments the generation and cancels the
    /// previously confirmed failed save state. The memory workspace does not generate unsaved
    /// states, but still increments the generation to allow for rejection of expired receipts
    /// within the window.
    ///
    /// @author kongweiguang
    fn mark_changed(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.memory_only {
            self.clean_working_snapshot = self.snapshot.clone();
            self.save_state = WorkspacePersistenceState::Clean;
            return;
        }
        self.save_state = if self.in_flight_save.is_some()
            || matches!(
                &self.save_state,
                WorkspacePersistenceState::Conflict { .. }
                    | WorkspacePersistenceState::OutcomeUnknown { .. }
                    | WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
            ) {
            self.save_state.clone()
        } else if self.snapshot == self.clean_working_snapshot {
            WorkspacePersistenceState::Clean
        } else {
            WorkspacePersistenceState::Dirty
        };
    }

    /// After saving the receipt, compare the current complete snapshot with the snapshot at the time of the request. This helps prevent the deletion of any new changes that occurred during the saving process.
    fn refresh_save_state(&mut self) {
        if self.snapshot == self.clean_working_snapshot {
            self.save_state = WorkspacePersistenceState::Clean;
        } else {
            self.save_state = WorkspacePersistenceState::Dirty;
        }
    }

    /// Failed CreatePane/ClosePane/CloseTab operations will retain the resource slot until an
    /// explicit retry is performed. Locking the entire workspace prevents users from seeing the
    /// failure status or initiating a retry. Therefore, only pure selection operations are allowed
    /// after receiving a failure response. Other gatekeeping mechanisms, such as saving conflicts,
    /// still take effect. Structural events like layout changes, tab closures, and grouping remain
    /// rejected by the original resource gatekeeper.
    fn ensure_selection_allowed_during_failed_resource(
        &self,
        selection_event: bool,
    ) -> AppResult<()> {
        if selection_event && self.failed_resource_operation_pending() {
            if matches!(
                &self.save_state,
                WorkspacePersistenceState::Conflict { .. }
                    | WorkspacePersistenceState::OutcomeUnknown { .. }
                    | WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
            ) {
                return Err(AppError::conflict("请先解决工作区保存冲突或回读结果"));
            }
            return Ok(());
        }
        self.ensure_no_pending_resource()
    }

    /// Only resource operations for which failure receipts have been received can be carried out.
    /// Candidates still waiting for acknowledgment cannot be selected, to avoid mistakenly marking
    /// unreconciled resources as retryable.
    fn failed_resource_operation_pending(&self) -> bool {
        self.pending_resource
            .as_ref()
            .is_some_and(|pending| pending.failed.is_some())
    }

    /// Only those split pane candidates whose failure receipts have been completed are recognized; candidates still waiting for ACK cannot be selected to avoid incorrect layout submission.
    fn failed_create_pane_pending(&self) -> bool {
        self.pending_resource.as_ref().is_some_and(|pending| {
            pending.failed.is_some()
                && matches!(
                    &pending.operation,
                    WorkspaceResourceOperation::CreatePane { .. }
                )
        })
    }

    /// After the user fails to switch away from the candidate, a retry should be successful. The
    /// system should then submit the current location of the user, rather than bringing the view
    /// back to the tag where the failure occurred. The candidate layout for CreatePane can be
    /// selected instantly. The candidates for ClosePane/CloseTab only include the closed
    /// structures. When selecting a candidate during `complete_resource_operation`, the system
    /// should re-converge using resources that are still valid within the candidate, to avoid
    /// overlapping between the two options. Only three selection fields are mirrored; the layout
    /// and candidate panes remain exclusive to the original operation.
    fn mirror_selection_into_failed_split_candidate(&mut self) {
        if !self.failed_create_pane_pending() {
            return;
        }
        let Some(pending) = self.pending_resource.as_mut() else {
            return;
        };
        pending.candidate.active_tab_id = self.snapshot.active_tab_id.clone();
        pending.candidate.focused_pane_id = self.snapshot.focused_pane_id.clone();
        pending.candidate.selected_machine_id = self.snapshot.selected_machine_id.clone();
    }

    /// Resource changes allow only one in-flight candidate; internal documents must also be reused before releasing the buffer, to avoid situations where the description remains intact but the actual content is lost.
    /// @author kongweiguang
    pub(crate) fn ensure_no_pending_resource(&self) -> AppResult<()> {
        if self.transfer_pending {
            return Err(AppError::conflict("请等待窗口转移完成"));
        }
        if self.pending_resource.is_some() {
            return Err(AppError::conflict("请先完成或取消当前工作区资源操作"));
        }
        if matches!(
            &self.save_state,
            WorkspacePersistenceState::Conflict { .. }
                | WorkspacePersistenceState::OutcomeUnknown { .. }
                | WorkspacePersistenceState::ReadbackConfirmedUncommitted { .. }
        ) {
            return Err(AppError::conflict("请先解决工作区保存冲突或回读结果"));
        }
        Ok(())
    }

    /// Limit the search scope to the persistent tables, preventing components from creating session targets out of thin air.
    fn pane(&self, pane_id: &PaneId) -> AppResult<&WorkspaceSessionPane> {
        self.snapshot
            .terminal_panes
            .iter()
            .find(|pane| &pane.id == pane_id)
            .ok_or_else(|| AppError::not_found("工作区 pane 不存在"))
    }

    /// The layout command can only be applied to those terminals that indeed have a recursive tree structure.
    fn terminal_tab(&self, tab_id: &TabId) -> AppResult<&WorkspaceSessionTab> {
        self.snapshot
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
            .ok_or_else(|| AppError::not_found("工作区标签不存在"))
    }

    /// The WorkspaceService does not maintain any state. Temporary instances are only responsible for verifying the necessary checks related to domain splitting, resizing, and closing operations.
    fn workspace_service(&self) -> kerminal_application::workspace::WorkspaceService {
        kerminal_application::workspace::WorkspaceService::new()
    }

    /// After the new pane is successfully created, it will be marked as “ready”. If the resource fails or is disabled, the corresponding old state will be deleted.
    fn sync_restore_status_after_change(&mut self, completed: &WorkspaceResourceOperation) {
        self.reconcile_restore_status_after_runtime_sync();
        if let WorkspaceResourceOperation::CreatePane { pane, .. } = completed {
            self.restore_status.insert(
                WorkspaceRestoreItemId::Pane(pane.id.clone()),
                WorkspaceRestoreStatus::Ready,
            );
        }
    }

    /// When the synchronized root state is confirmed to be in the running state, the old state of the items will be retained. Additionally, any newly created and supported resources will be marked as “Ready”.
    fn reconcile_restore_status_after_runtime_sync(&mut self) {
        let previous = std::mem::take(&mut self.restore_status);
        self.restore_status = initial_restore_status(&self.snapshot);
        for (item_id, status) in &mut self.restore_status {
            if let Some(previous_status) = previous.get(item_id) {
                *status = *previous_status;
            } else if *status
                != WorkspaceRestoreStatus::Failed(WorkspaceRestoreFailure::UnsupportedTab)
            {
                *status = WorkspaceRestoreStatus::Ready;
            }
        }
    }
}

/// Fallback is used for waiting for the factory response. If the protocol is unknown or the target is not available, no fallback to other resources will occur.
/// @author kongweiguang
fn initial_restore_status(
    snapshot: &WorkspaceSessionSnapshot,
) -> BTreeMap<WorkspaceRestoreItemId, WorkspaceRestoreStatus> {
    let mut status = BTreeMap::new();
    for tab in &snapshot.terminal_tabs {
        match tab {
            WorkspaceSessionTab::Terminal { layout, .. } => {
                for pane_id in layout.pane_ids() {
                    let state = snapshot
                        .terminal_panes
                        .iter()
                        .find(|pane| pane.id == pane_id)
                        .map_or(
                            WorkspaceRestoreStatus::Failed(WorkspaceRestoreFailure::MissingTarget),
                            |pane| restore_status_for_target(pane.target.as_ref()),
                        );
                    status.insert(WorkspaceRestoreItemId::Pane(pane_id), state);
                }
            }
            WorkspaceSessionTab::FileWorkspace { id, target, .. }
            | WorkspaceSessionTab::WorkspaceFile { id, target, .. } => {
                status.insert(
                    WorkspaceRestoreItemId::Tab(id.clone()),
                    restore_status_for_target(Some(target)),
                );
            }
            WorkspaceSessionTab::Unsupported { id, .. } => {
                status.insert(
                    WorkspaceRestoreItemId::Tab(id.clone()),
                    WorkspaceRestoreStatus::Failed(WorkspaceRestoreFailure::UnsupportedTab),
                );
            }
            WorkspaceSessionTab::SftpTransfer { id, .. }
            | WorkspaceSessionTab::Extension { id, .. } => {
                status.insert(
                    WorkspaceRestoreItemId::Tab(id.clone()),
                    WorkspaceRestoreStatus::Pending,
                );
            }
        }
    }
    status
}

/// Both the local and plugin host targets must be restored by the Root. Missing or unavailable targets cannot be disguised as sessions that are about to be launched.
///
/// @author kongweiguang
fn restore_status_for_target(target: Option<&WorkspaceTargetRef>) -> WorkspaceRestoreStatus {
    match target {
        Some(WorkspaceTargetRef::Unavailable { reason, .. }) => {
            WorkspaceRestoreStatus::Failed(WorkspaceRestoreFailure::UnavailableTarget(*reason))
        }
        Some(WorkspaceTargetRef::Local { .. })
        | Some(WorkspaceTargetRef::Ssh { .. })
        | Some(WorkspaceTargetRef::Telnet { .. })
        | Some(WorkspaceTargetRef::Serial { .. })
        | Some(WorkspaceTargetRef::DockerContainer { .. })
        | Some(WorkspaceTargetRef::PluginHost { .. }) => WorkspaceRestoreStatus::Pending,
        None => WorkspaceRestoreStatus::Failed(WorkspaceRestoreFailure::MissingTarget),
    }
}

/// For new file hosts, just like for documents, it is necessary to clearly define the target. This helps prevent ordinary synchronization from disguising irrecoverable resources as being in a Ready state.
/// @author kongweiguang
fn validate_new_runtime_targets(
    previous: &WorkspaceSessionSnapshot,
    next: &WorkspaceSessionSnapshot,
    transient_local_container: Option<TransientLocalContainerBinding<'_>>,
) -> AppResult<()> {
    for pane in &next.terminal_panes {
        if previous
            .terminal_panes
            .iter()
            .any(|existing| existing.id == pane.id)
        {
            continue;
        }
        if transient_local_container
            .is_some_and(|binding| transient_local_container_matches(next, pane, binding))
        {
            continue;
        }
        if matches!(
            restore_status_for_target(pane.target.as_ref()),
            WorkspaceRestoreStatus::Failed(_)
        ) {
            return Err(AppError::invalid("新建终端 pane 必须有明确且可用的目标"));
        }
    }
    for tab in &next.terminal_tabs {
        if previous
            .terminal_tabs
            .iter()
            .any(|existing| existing.id() == tab.id())
        {
            continue;
        }
        if let WorkspaceSessionTab::WorkspaceFile {
            target: WorkspaceTargetRef::Unavailable { .. },
            ..
        }
        | WorkspaceSessionTab::FileWorkspace {
            target: WorkspaceTargetRef::Unavailable { .. },
            ..
        } = tab
        {
            return Err(AppError::invalid("新建文件标签不能使用不可用目标"));
        }
    }
    Ok(())
}

/// It only accepts temporary containers that are specified by the Root and belong to the same machine. Any other resources with a value of “target=None” will still be refused for synchronization.
///
/// @author kongweiguang
fn transient_local_container_matches(
    snapshot: &WorkspaceSessionSnapshot,
    pane: &WorkspaceSessionPane,
    binding: TransientLocalContainerBinding<'_>,
) -> bool {
    !binding.container_id.is_empty()
        && pane.id == *binding.pane_id
        && pane.mode == WorkspacePaneMode::Container
        && pane.target.is_none()
        && pane.remote_host_id.is_none()
        && pane.container_id.as_deref() == Some(binding.container_id)
        && snapshot.terminal_tabs.iter().any(|tab| {
            tab.id() == binding.tab_id
                && tab
                    .terminal_layout()
                    .is_some_and(|layout| layout.contains_pane(binding.pane_id))
        })
}

/// After closing the current tab, select the next instance of the same index. All pane records will be deleted only from the layout that was closed.
fn remove_tab_from_snapshot(snapshot: &mut WorkspaceSessionSnapshot, index: usize) {
    let tab = snapshot.terminal_tabs.remove(index);
    if let Some(layout) = tab.terminal_layout() {
        let removed = layout
            .pane_ids()
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        snapshot
            .terminal_panes
            .retain(|pane| !removed.contains(&pane.id));
    }
    let was_active = snapshot.active_tab_id.as_ref() == Some(tab.id());
    if was_active {
        let next = snapshot
            .terminal_tabs
            .get(index.min(snapshot.terminal_tabs.len().saturating_sub(1)))
            .cloned();
        if let Some(next) = next {
            set_active_tab(snapshot, &next);
        } else {
            snapshot.active_tab_id = None;
            snapshot.focused_pane_id = None;
            snapshot.selected_machine_id = None;
        }
    } else if snapshot.focused_pane_id.as_ref().is_some_and(|focused| {
        !snapshot
            .terminal_panes
            .iter()
            .any(|pane| &pane.id == focused)
    }) {
        snapshot.focused_pane_id = None;
    }
}

/// When the candidate is closed, users are allowed to switch between tabs and panes during the
/// waiting period. When submitting the entire playback candidate, the selected items will be
/// brought back to the state they were in at the time of closing the candidate, and then persisted
/// again. This pure function is based on the selections that still point to the candidate resources
/// in the current snapshot. It also ensures that the focused pane belongs to the final active tab,
/// and the selected machine follows the final focus: the active tab must still be among the
/// candidates, and the focused pane must belong to the layout of that tab or still exist among the
/// candidates. Otherwise, the valid focus of the candidate itself or the first pane of that tab
/// will be used for fallback, to avoid submitting an invalid snapshot.
///
/// @author kongweiguang
fn reconciled_close_candidate_selection(
    current: &WorkspaceSessionSnapshot,
    candidate: &WorkspaceSessionSnapshot,
) -> (Option<TabId>, Option<PaneId>, Option<String>) {
    let retained_active_tab_id = current.active_tab_id.as_ref().filter(|tab_id| {
        candidate
            .terminal_tabs
            .iter()
            .any(|tab| tab.id() == *tab_id)
    });
    let active_tab_id = retained_active_tab_id
        .cloned()
        .or_else(|| candidate.active_tab_id.clone());
    let active_tab = active_tab_id.as_ref().and_then(|tab_id| {
        candidate
            .terminal_tabs
            .iter()
            .find(|tab| tab.id() == tab_id)
    });
    let active_layout = active_tab.and_then(WorkspaceSessionTab::terminal_layout);

    let current_focus_is_retained = current.focused_pane_id.as_ref().is_some_and(|focused| {
        candidate
            .terminal_panes
            .iter()
            .any(|pane| &pane.id == focused)
            && active_layout.is_some_and(|layout| layout.contains_pane(focused))
    });
    let candidate_focus_is_retained = candidate
        .focused_pane_id
        .as_ref()
        .is_some_and(|focused| active_layout.is_some_and(|layout| layout.contains_pane(focused)));
    let focused_pane_id = if current_focus_is_retained {
        current.focused_pane_id.clone()
    } else if candidate_focus_is_retained {
        candidate.focused_pane_id.clone()
    } else {
        active_layout.and_then(|layout| layout.pane_ids().first().cloned())
    };

    let selected_machine_id = focused_pane_id
        .as_ref()
        .and_then(|focused| {
            candidate
                .terminal_panes
                .iter()
                .find(|pane| &pane.id == focused)
        })
        .map(|pane| pane.machine_id.clone())
        .or_else(|| active_tab.and_then(tab_selected_machine_id));
    (active_tab_id, focused_pane_id, selected_machine_id)
}

/// Non-terminal tags do not have a focus panel; the machine is assigned based on the tag itself. Extended or unknown tags do not determine the machine’s ownership.
/// @author kongweiguang
fn tab_selected_machine_id(tab: &WorkspaceSessionTab) -> Option<String> {
    match tab {
        WorkspaceSessionTab::Terminal { machine_id, .. }
        | WorkspaceSessionTab::SftpTransfer { machine_id, .. }
        | WorkspaceSessionTab::FileWorkspace { machine_id, .. }
        | WorkspaceSessionTab::WorkspaceFile { machine_id, .. } => Some(machine_id.clone()),
        WorkspaceSessionTab::Extension { .. } | WorkspaceSessionTab::Unsupported { .. } => None,
    }
}

/// When activating a subsequent tab, the focus will be reattached to its first panel. Extended tabs do not inherit the focus from the previous tab.
/// @author kongweiguang
fn set_active_tab(snapshot: &mut WorkspaceSessionSnapshot, tab: &WorkspaceSessionTab) {
    snapshot.active_tab_id = Some(tab.id().clone());
    match tab {
        WorkspaceSessionTab::Terminal {
            layout, machine_id, ..
        } => {
            snapshot.focused_pane_id = layout.pane_ids().first().cloned();
            snapshot.selected_machine_id = snapshot
                .focused_pane_id
                .as_ref()
                .and_then(|focused| {
                    snapshot
                        .terminal_panes
                        .iter()
                        .find(|pane| &pane.id == focused)
                })
                .map(|pane| pane.machine_id.clone())
                .or_else(|| Some(machine_id.clone()));
        }
        WorkspaceSessionTab::SftpTransfer { machine_id, .. }
        | WorkspaceSessionTab::FileWorkspace { machine_id, .. }
        | WorkspaceSessionTab::WorkspaceFile { machine_id, .. } => {
            snapshot.focused_pane_id = None;
            snapshot.selected_machine_id = Some(machine_id.clone());
        }
        WorkspaceSessionTab::Extension { .. } | WorkspaceSessionTab::Unsupported { .. } => {
            snapshot.focused_pane_id = None;
            snapshot.selected_machine_id = None;
        }
    }
}

/// Update the group references for tags without affecting the layout, expansion status, or running resources.
/// @author kongweiguang
fn set_tab_group(tab: &mut WorkspaceSessionTab, group_id: Option<WorkspaceTabGroupId>) {
    match tab {
        WorkspaceSessionTab::Terminal { tab_group_id, .. }
        | WorkspaceSessionTab::SftpTransfer { tab_group_id, .. }
        | WorkspaceSessionTab::FileWorkspace { tab_group_id, .. }
        | WorkspaceSessionTab::WorkspaceFile { tab_group_id, .. }
        | WorkspaceSessionTab::Extension { tab_group_id, .. }
        | WorkspaceSessionTab::Unsupported { tab_group_id, .. } => *tab_group_id = group_id,
    }
}

/// The order of the persisted groups is fixed to the positions where they first appear in the v3 tabs. Empty groups are added sequentially based on their IDs.
fn ordered_tab_group_ids(snapshot: &WorkspaceSessionSnapshot) -> Vec<WorkspaceTabGroupId> {
    let mut ordered = Vec::with_capacity(snapshot.tab_groups.len());
    let mut seen = BTreeSet::new();
    for tab in &snapshot.terminal_tabs {
        if let Some(group_id) = tab.tab_group_id()
            && seen.insert(group_id.clone())
        {
            ordered.push(group_id.clone());
        }
    }
    for group_id in snapshot.tab_groups.keys() {
        if seen.insert(group_id.clone()) {
            ordered.push(group_id.clone());
        }
    }
    ordered
}

/// Top-level tag bar: Ungrouped tags are displayed as separate blocks. Tags within the same group are combined into one block, allowing for flexible arrangement and unified handling.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
enum TabBarBlock {
    Ungrouped(usize),
    Group {
        group_id: WorkspaceTabGroupId,
        indices: Vec<usize>,
    },
}

/// Created a tiling order that matches the tab bar layout used in Chrome/Edge: regular tabs remain in their original positions, while tabs from the same group are grouped together at the first occurrence of that group.
///
/// @author kongweiguang
fn ordered_tab_indices(snapshot: &WorkspaceSessionSnapshot) -> Vec<usize> {
    let mut indices = Vec::with_capacity(snapshot.terminal_tabs.len());
    let mut emitted_groups = BTreeSet::new();
    for (index, tab) in snapshot.terminal_tabs.iter().enumerate() {
        match tab.tab_group_id() {
            None => indices.push(index),
            Some(group_id) => {
                if emitted_groups.insert(group_id.clone()) {
                    indices.extend(snapshot.terminal_tabs.iter().enumerate().filter_map(
                        |(candidate_index, candidate)| {
                            (candidate.tab_group_id() == Some(group_id)).then_some(candidate_index)
                        },
                    ));
                }
            }
        }
    }
    indices
}

/// The standardized tag indices are folded into top-level block sequences, ensuring that the entire group movement does not disrupt the order of other tags or affect the arrangement of surrounding tags.
///
/// @author kongweiguang
fn ordered_tab_blocks(snapshot: &WorkspaceSessionSnapshot) -> Vec<TabBarBlock> {
    let mut blocks: Vec<TabBarBlock> = Vec::new();
    for index in ordered_tab_indices(snapshot) {
        match snapshot.terminal_tabs[index].tab_group_id() {
            None => blocks.push(TabBarBlock::Ungrouped(index)),
            Some(group_id) => {
                if let Some(TabBarBlock::Group {
                    group_id: last_id,
                    indices,
                }) = blocks.last_mut()
                    && last_id == group_id
                {
                    indices.push(index);
                } else {
                    blocks.push(TabBarBlock::Group {
                        group_id: group_id.clone(),
                        indices: vec![index],
                    });
                }
            }
        }
    }
    blocks
}

/// Restore the top-level block sequence into a flat index sequence. This allows us to determine whether there has been any actual rearrangement before submitting the entire group of movements.
///
/// @author kongweiguang
fn flatten_tab_blocks(blocks: &[TabBarBlock]) -> Vec<usize> {
    let mut indices = Vec::new();
    for block in blocks {
        match block {
            TabBarBlock::Ungrouped(index) => indices.push(*index),
            TabBarBlock::Group {
                indices: group_indices,
                ..
            } => indices.extend_from_slice(group_indices),
        }
    }
    indices
}

/// After the group affiliation changes, the persistence array is standardized according to `ordered_tab_indices`, ensuring that the order of persistence on disk is consistent with the continuous display on the UI.
///
/// @author kongweiguang
fn normalize_contiguous_tab_order(snapshot: &mut WorkspaceSessionSnapshot) {
    let ordered = ordered_tab_indices(snapshot);
    let already_ordered = ordered.iter().enumerate().all(|(pos, index)| pos == *index);
    if !already_ordered {
        snapshot.terminal_tabs = ordered
            .into_iter()
            .map(|index| snapshot.terminal_tabs[index].clone())
            .collect();
    }
}

/// After the last member in the group leaves, closes their account, or exits the group, the empty group should be cleaned up accordingly. This helps to prevent the existence of empty groups that may result from different operation paths.
///
/// @author kongweiguang
fn prune_empty_tab_group(
    snapshot: &mut WorkspaceSessionSnapshot,
    group_id: Option<&WorkspaceTabGroupId>,
) {
    let Some(group_id) = group_id else {
        return;
    };
    if !snapshot
        .terminal_tabs
        .iter()
        .any(|tab| tab.tab_group_id() == Some(group_id))
    {
        snapshot.tab_groups.remove(group_id);
    }
}

/// When creating new groups, the system will prioritize choosing the color that is used least among the available colors. This helps to prevent situations where multiple groups appear uniformly grayed out, or where contrasting colors are used consecutively.
///
/// @author kongweiguang
fn next_auto_tab_group_color(
    groups: &BTreeMap<WorkspaceTabGroupId, WorkspaceTabGroup>,
) -> WorkspaceTabGroupColor {
    const AUTO_PALETTE: [WorkspaceTabGroupColor; 7] = [
        WorkspaceTabGroupColor::Blue,
        WorkspaceTabGroupColor::Mint,
        WorkspaceTabGroupColor::Purple,
        WorkspaceTabGroupColor::Amber,
        WorkspaceTabGroupColor::Pink,
        WorkspaceTabGroupColor::Teal,
        WorkspaceTabGroupColor::Orange,
    ];
    AUTO_PALETTE
        .iter()
        .min_by_key(|candidate| {
            groups
                .values()
                .filter(|group| group.color.as_ref() == Some(*candidate))
                .count()
        })
        .cloned()
        .unwrap_or(WorkspaceTabGroupColor::Blue)
}

/// The group and tag titles are also filtered to remove any blank or control characters at the controller boundary, afin of preventing other users from bypassing the form validation checks.
fn validate_workspace_title(raw_title: &str) -> AppResult<String> {
    let title = raw_title.trim();
    if title.is_empty() {
        return Err(AppError::invalid("工作区名称不能为空"));
    }
    if title.chars().any(char::is_control) {
        return Err(AppError::invalid("工作区名称不能包含控制字符"));
    }
    Ok(title.to_owned())
}

/// You can create or rename group-specific rules that are insensitive to case sensitivity. This function allows you to exclude groups that are currently being renamed from these rules.
fn ensure_unique_group_title(
    snapshot: &WorkspaceSessionSnapshot,
    title: &str,
    excluded_group_id: Option<&WorkspaceTabGroupId>,
) -> AppResult<()> {
    let normalized = title.trim().to_lowercase();
    if snapshot.tab_groups.iter().any(|(group_id, group)| {
        Some(group_id) != excluded_group_id && group.title.trim().to_lowercase() == normalized
    }) {
        return Err(AppError::conflict("已有同名工作区分组"));
    }
    Ok(())
}

/// Only the tag title is changed. The status of the target, layout, and plugin provider remains unchanged.
/// @author kongweiguang
fn set_tab_title(tab: &mut WorkspaceSessionTab, title: String) {
    match tab {
        WorkspaceSessionTab::Terminal { title: current, .. }
        | WorkspaceSessionTab::SftpTransfer { title: current, .. }
        | WorkspaceSessionTab::FileWorkspace { title: current, .. }
        | WorkspaceSessionTab::WorkspaceFile { title: current, .. }
        | WorkspaceSessionTab::Extension { title: current, .. }
        | WorkspaceSessionTab::Unsupported { title: current, .. } => *current = title,
    }
}

/// Disabling batch retries ensures that only operations involving the same anchor point are allowed. Other user actions will not be considered as part of the same batch, preventing confusion between different operations.
///
/// @author kongweiguang
fn same_close_batch_intent(
    original: &WorkspaceCloseBatchIntent,
    retry: &WorkspaceCloseBatchIntent,
) -> bool {
    match (original, retry) {
        (
            WorkspaceCloseBatchIntent::Group {
                group_id: original_group,
                ..
            },
            WorkspaceCloseBatchIntent::Group {
                group_id: retry_group,
                ..
            },
        ) => original_group == retry_group,
        (
            WorkspaceCloseBatchIntent::ToRight {
                anchor_tab_id: original_anchor,
                ..
            },
            WorkspaceCloseBatchIntent::ToRight {
                anchor_tab_id: retry_anchor,
                ..
            },
        ) => original_anchor == retry_anchor,
        (
            WorkspaceCloseBatchIntent::Others {
                keep_tab_id: original_keep,
                ..
            },
            WorkspaceCloseBatchIntent::Others {
                keep_tab_id: retry_keep,
                ..
            },
        ) => original_keep == retry_keep,
        (
            WorkspaceCloseBatchIntent::GroupOthers {
                group_id: original_group,
                keep_tab_id: original_keep,
                ..
            },
            WorkspaceCloseBatchIntent::GroupOthers {
                group_id: retry_group,
                keep_tab_id: retry_keep,
                ..
            },
        ) => original_group == retry_group && original_keep == retry_keep,
        (
            WorkspaceCloseBatchIntent::OutsideGroup {
                group_id: original_group,
                keep_tab_ids: original_keep,
                ..
            },
            WorkspaceCloseBatchIntent::OutsideGroup {
                group_id: retry_group,
                keep_tab_ids: retry_keep,
                ..
            },
        ) => original_group == retry_group && original_keep == retry_keep,
        _ => false,
    }
}

/// Close each item one by one. Ensure that the target and the retention group/anchor point still correspond to the snapshot when clicked, to prevent the scope of changes during confirmation from expanding.
///
/// @author kongweiguang
fn validate_close_batch_intent(
    snapshot: &WorkspaceSessionSnapshot,
    intent: &WorkspaceCloseBatchIntent,
) -> AppResult<()> {
    let ordered_ids = ordered_tab_indices(snapshot)
        .into_iter()
        .filter_map(|index| {
            snapshot
                .terminal_tabs
                .get(index)
                .map(|tab| tab.id().clone())
        })
        .collect::<Vec<_>>();
    let expected = match intent {
        WorkspaceCloseBatchIntent::Group { group_id, .. } => {
            let group_id = WorkspaceTabGroupId::parse(group_id)?;
            if !snapshot.tab_groups.contains_key(&group_id) {
                return Err(AppError::not_found("工作区标签组不存在"));
            }
            ordered_ids
                .into_iter()
                .filter(|tab_id| {
                    snapshot
                        .terminal_tabs
                        .iter()
                        .find(|tab| tab.id() == tab_id)
                        .and_then(WorkspaceSessionTab::tab_group_id)
                        == Some(&group_id)
                })
                .collect::<Vec<_>>()
        }
        WorkspaceCloseBatchIntent::ToRight { anchor_tab_id, .. } => {
            let Some(anchor_index) = ordered_ids
                .iter()
                .position(|tab_id| tab_id == anchor_tab_id)
            else {
                return Err(AppError::not_found("右侧关闭锚点标签不存在"));
            };
            ordered_ids.into_iter().skip(anchor_index + 1).collect()
        }
        WorkspaceCloseBatchIntent::Others { keep_tab_id, .. } => {
            if !ordered_ids.iter().any(|tab_id| tab_id == keep_tab_id) {
                return Err(AppError::not_found("保留标签不存在"));
            }
            ordered_ids
                .into_iter()
                .filter(|tab_id| tab_id != keep_tab_id)
                .collect()
        }
        WorkspaceCloseBatchIntent::GroupOthers {
            group_id,
            keep_tab_id,
            ..
        } => {
            let group_id = WorkspaceTabGroupId::parse(group_id)?;
            if !snapshot.tab_groups.contains_key(&group_id) {
                return Err(AppError::not_found("工作区标签组不存在"));
            }
            let group_members = ordered_ids
                .iter()
                .filter(|tab_id| {
                    snapshot
                        .terminal_tabs
                        .iter()
                        .find(|tab| tab.id() == *tab_id)
                        .and_then(WorkspaceSessionTab::tab_group_id)
                        == Some(&group_id)
                })
                .collect::<Vec<_>>();
            if !group_members.contains(&keep_tab_id) {
                return Err(AppError::not_found("保留标签不属于该分组"));
            }
            group_members
                .into_iter()
                .filter(|tab_id| *tab_id != keep_tab_id)
                .cloned()
                .collect()
        }
        WorkspaceCloseBatchIntent::OutsideGroup {
            group_id,
            keep_tab_ids,
            ..
        } => {
            let group_id = WorkspaceTabGroupId::parse(group_id)?;
            if !snapshot.tab_groups.contains_key(&group_id) {
                return Err(AppError::not_found("工作区标签组不存在"));
            }
            let actual_members = ordered_ids
                .iter()
                .filter(|tab_id| {
                    snapshot
                        .terminal_tabs
                        .iter()
                        .find(|tab| tab.id() == *tab_id)
                        .and_then(WorkspaceSessionTab::tab_group_id)
                        == Some(&group_id)
                })
                .cloned()
                .collect::<Vec<_>>();
            if actual_members.as_slice() != keep_tab_ids.as_slice() {
                return Err(AppError::conflict("保留分组成员已变化，请重新选择"));
            }
            ordered_ids
                .into_iter()
                .filter(|tab_id| !actual_members.contains(tab_id))
                .collect()
        }
    };
    if expected != intent.tab_ids() {
        return Err(AppError::conflict("批量关闭目标已变化，请重新选择"));
    }
    Ok(())
}

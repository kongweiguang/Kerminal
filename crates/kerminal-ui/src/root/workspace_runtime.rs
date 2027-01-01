//! The Workspace persistence panel maintains a mapping between the short-term runtime state of the panel and the actual terminal session.
//!
//! SessionId, snapshot, and connection targets are only retained within the process. The persistent snapshot still only stores the frozen pane ID/target.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use gpui_kit::SharedString;
use kerminal_application::platform::external_launch::ExternalTargetLease;
use kerminal_application::{
    sessions::UiSessionBinding,
    workspace::{WorkspaceSessionPane, WorkspaceSessionSnapshot, WorkspaceSessionTab},
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::{SessionOwner, SessionTarget, TerminalSize},
    workspace::TerminalLayoutNode,
};
use kerminal_terminal::snapshot::{RenderSnapshot, RenderSnapshotRequest};

use super::session_queue::{SnapshotRequestGate, SnapshotRequestToken};

/// The actual resource state of Pane; failure to restore will not result in the replacement of the default shell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RuntimePanePhase {
    RestorePending,
    Ready,
    RestoreFailed,
    Closing,
    CloseFailed,
}

/// Root uses this error to determine whether to display a prompt and attempt a retry. It does not include the details of the connection error, nor any persistent paths related to that error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WorkspaceRuntimeError {
    InvalidSnapshot,
    DuplicatePane,
    PaneMissing,
    PaneNotRestorable,
    DuplicateSession,
    SessionMismatch,
    PaneNotReady,
    OrphanCleanupMissing,
    OrphanCleanupInProgress,
    OrphanCleanupGenerationExhausted,
}

/// The actual resource status of a single persistent pane. The SessionId is never written back to WorkspaceSessionPane.
pub(super) struct RuntimeTerminalPane {
    pub tab_id: TabId,
    pub persisted: WorkspaceSessionPane,
    pub phase: RuntimePanePhase,
    pub session_id: Option<SessionId>,
    /// Only a naturally retired view can regain read-only history access after close cleanup fails.
    pub retired_history_binding: Option<UiSessionBinding>,
    pub target: Option<SessionTarget>,
    /// The grid of the last engine snapshot; the resized operation has been completed. Only this value is updated, and it is not disguised as a PTY ACK.
    pub view_size: TerminalSize,
    pub size: TerminalSize,
    /// It only represents the resized values that have been successfully acknowledged by the server. Failed or pending resized values cannot overwrite this value.
    pub pending_resize: Option<TerminalSize>,
    /// Independently record read-only historical data, avoiding the need to incorporate the dimensions of the historical canvas into the running state’s PTY confirmation process.
    pub pending_history_view_resize: Option<TerminalSize>,
    pub snapshot: Option<RenderSnapshot>,
    /// Only the directories that have been passed through the snapshot gate during the current session are cached. Metadata related to resized screens is cleared and not written back to the persistent workspace.
    pub current_working_directory: Option<Arc<str>>,
    /// The Pane-level security status is displayed directly in the split pane, preventing the loss of ownership due to only the global window status being lost.
    pub status: Option<SharedString>,
    pub last_snapshot_error: bool,
    /// External targets are owned by the pane owner. Temporary connections cannot be released in advance in case of failures or retries.
    pub external_lease: Option<ExternalTargetLease>,
    /// Temporary connections exist only within this process. The saved boundaries are filtered based on the identity of each pane/tab.
    pub transient: bool,
    /// The SFTP follow-up process initiated from the outside only consumes resources once, and that is only when the terminal session is fully ready.
    pub open_sftp_after_connect: bool,
    snapshot_gate: SnapshotRequestGate,
    snapshot_in_flight: Option<InFlightSnapshot>,
    snapshot_dirty: bool,
}

/// A single pane allows only one snapshot RPC at a time; sessions and tokens together prevent the deletion of old receipts to accommodate new requests.
#[derive(Clone, Debug, Eq, PartialEq)]
struct InFlightSnapshot {
    session_id: SessionId,
    token: SnapshotRequestToken,
}

/// Pass in the value of the session owner who is no longer bound to the pane. Maintain the lease relationship without assigning any new resources.
///
/// @author kongweiguang
pub(super) struct OrphanCleanupInput {
    pub(super) tab_id: TabId,
    pub(super) pane_id: PaneId,
    pub(super) session_id: SessionId,
    pub(super) target: SessionTarget,
    pub(super) size: TerminalSize,
    pub(super) snapshot: Option<RenderSnapshot>,
    pub(super) status: SharedString,
    pub(super) external_lease: Option<ExternalTargetLease>,
    pub(super) transient: bool,
}

/// The resource has been created, but it cannot be safely bound back to the original pane. The visibility of the “cleanup owner” is also not available in this case. The lease will only be released along with the actual close acknowledgment.
pub(super) struct OrphanCleanupSession {
    pub tab_id: TabId,
    pub pane_id: PaneId,
    pub session_id: SessionId,
    pub target: SessionTarget,
    pub size: TerminalSize,
    pub snapshot: Option<RenderSnapshot>,
    pub status: SharedString,
    pub external_lease: Option<ExternalTargetLease>,
    pub transient: bool,
    /// Every time we start the cleanup process, we reject any late “close” receipts from the previous round.
    pub cleanup_generation: u64,
    /// Only one close future operation can be performed using the same real SessionId at a time.
    pub cleanup_in_flight: bool,
}

/// In the fully operational state, values are held in terms of leases, snapshots, and gate stages. No closure receipts are generated during the transition period.
pub(super) struct DetachedRuntimeTab {
    pub(super) tab_id: TabId,
    pub(super) layout: TerminalLayoutNode,
    pub(super) panes: Vec<(PaneId, RuntimeTerminalPane)>,
}

/// Terminal pane mapping table; resources can be inserted or removed after the external tab’s lifecycle is completed.
pub(super) struct WorkspaceRuntime {
    panes: HashMap<PaneId, RuntimeTerminalPane>,
    pane_by_session: HashMap<SessionId, PaneId>,
    layouts_by_tab: HashMap<TabId, TerminalLayoutNode>,
    orphan_cleanup: HashMap<SessionId, OrphanCleanupSession>,
}

impl WorkspaceRuntime {
    /// Only tags that are complete and not currently closed are selected. The mapping is changed only after each pane is verified, and the session closure is not invoked.
    ///
    /// @author kongweiguang
    pub fn detach_terminal_tab(
        &mut self,
        tab_id: &TabId,
    ) -> Result<DetachedRuntimeTab, WorkspaceRuntimeError> {
        let layout = self
            .layouts_by_tab
            .get(tab_id)
            .cloned()
            .ok_or(WorkspaceRuntimeError::InvalidSnapshot)?;
        let pane_ids = layout.pane_ids();
        if pane_ids.is_empty()
            || self
                .panes
                .iter()
                .any(|(id, pane)| &pane.tab_id == tab_id && !pane_ids.contains(id))
        {
            return Err(WorkspaceRuntimeError::InvalidSnapshot);
        }
        for pane_id in &pane_ids {
            let pane = self
                .panes
                .get(pane_id)
                .ok_or(WorkspaceRuntimeError::PaneMissing)?;
            if &pane.tab_id != tab_id
                || matches!(
                    pane.phase,
                    RuntimePanePhase::Closing | RuntimePanePhase::CloseFailed
                )
            {
                return Err(WorkspaceRuntimeError::PaneNotReady);
            }
            if let Some(session_id) = &pane.session_id
                && (self.pane_by_session.get(session_id) != Some(pane_id)
                    || pane.target.is_none()
                    || self.orphan_cleanup.contains_key(session_id))
            {
                return Err(WorkspaceRuntimeError::SessionMismatch);
            }
        }
        let mut panes = Vec::with_capacity(pane_ids.len());
        for pane_id in pane_ids {
            let Some(pane) = self.panes.remove(&pane_id) else {
                for (id, pane) in panes {
                    self.panes.insert(id, pane);
                }
                return Err(WorkspaceRuntimeError::PaneMissing);
            };
            panes.push((pane_id, pane));
        }
        for (_, pane) in &panes {
            if let Some(session_id) = &pane.session_id {
                self.pane_by_session.remove(session_id);
            }
        }
        self.layouts_by_tab.remove(tab_id);
        Ok(DetachedRuntimeTab {
            tab_id: tab_id.clone(),
            layout,
            panes,
        })
    }

    /// Before changing the controller, perform a pre-check on all currently running instances. This ensures that even if the target fails, the source payload remains intact.
    ///
    /// @author kongweiguang
    pub fn can_insert_detached_terminal_tab(&self, detached: &DetachedRuntimeTab) -> bool {
        let pane_ids = detached.layout.pane_ids();
        let mut sessions = HashSet::new();
        let mut seen_panes = HashSet::new();
        !(detached.layout.validate().is_err()
            || self.layouts_by_tab.contains_key(&detached.tab_id)
            || pane_ids.len() != detached.panes.len()
            || detached.panes.iter().any(|(id, pane)| {
                !pane_ids.contains(id)
                    || !seen_panes.insert(id.clone())
                    || &pane.persisted.id != id
                    || pane.tab_id != detached.tab_id
                    || matches!(
                        pane.phase,
                        RuntimePanePhase::Closing | RuntimePanePhase::CloseFailed
                    )
                    || (pane.session_id.is_some() && pane.target.is_none())
                    || self.panes.contains_key(id)
                    || pane.session_id.as_ref().is_some_and(|session_id| {
                        !sessions.insert(session_id.clone())
                            || self.pane_by_session.contains_key(session_id)
                            || self.orphan_cleanup.contains_key(session_id)
                    })
            }))
    }

    /// First, verify all identities in the target, then take control of the pane based on the
    /// values. Proceed to roll back the previous generation of gatekeepers to reject any late
    /// snapshots from the old windows. In case of failure, return the complete payload intact,
    /// ensuring that the rollback ownership is preserved, and avoiding the propagation of incorrect
    /// values along the successful path.
    ///
    /// @author kongweiguang
    pub fn insert_detached_terminal_tab(
        &mut self,
        mut detached: DetachedRuntimeTab,
    ) -> Result<(), (WorkspaceRuntimeError, Box<DetachedRuntimeTab>)> {
        if !self.can_insert_detached_terminal_tab(&detached) {
            return Err((WorkspaceRuntimeError::InvalidSnapshot, Box::new(detached)));
        }
        self.layouts_by_tab.insert(detached.tab_id, detached.layout);
        for (pane_id, mut pane) in detached.panes.drain(..) {
            pane.snapshot_gate.invalidate();
            pane.snapshot_in_flight = None;
            pane.snapshot_dirty = true;
            if let Some(session_id) = &pane.session_id {
                self.pane_by_session
                    .insert(session_id.clone(), pane_id.clone());
            }
            self.panes.insert(pane_id, pane);
        }
        Ok(())
    }

    /// Restore the terminal pane intent from the verified v3 snapshot. The SFTP/File tab will be assigned to their respective feature owners.
    pub fn from_snapshot(
        snapshot: &WorkspaceSessionSnapshot,
    ) -> Result<Self, WorkspaceRuntimeError> {
        if snapshot.validate().is_err() {
            return Err(WorkspaceRuntimeError::InvalidSnapshot);
        }
        let persisted_panes = snapshot
            .terminal_panes
            .iter()
            .map(|pane| (pane.id.clone(), pane))
            .collect::<HashMap<_, _>>();
        let mut runtime = Self::default();
        for tab in &snapshot.terminal_tabs {
            let WorkspaceSessionTab::Terminal {
                id: tab_id, layout, ..
            } = tab
            else {
                continue;
            };
            runtime.register_tab_layout(tab_id.clone(), layout.clone());
            for pane_id in layout.pane_ids() {
                let pane = persisted_panes
                    .get(&pane_id)
                    .ok_or(WorkspaceRuntimeError::InvalidSnapshot)?;
                runtime.register_pending_pane(tab_id.clone(), (*pane).clone())?;
            }
        }
        Ok(runtime)
    }

    /// First, put the candidate pane of the reducer into the running state placeholder. It will not modify the persistent snapshot until the resource creation is successful.
    pub fn register_pending_pane(
        &mut self,
        tab_id: TabId,
        pane: WorkspaceSessionPane,
    ) -> Result<(), WorkspaceRuntimeError> {
        if self.panes.contains_key(&pane.id) {
            return Err(WorkspaceRuntimeError::DuplicatePane);
        }
        self.panes.insert(
            pane.id.clone(),
            RuntimeTerminalPane {
                tab_id,
                persisted: pane,
                phase: RuntimePanePhase::RestorePending,
                session_id: None,
                retired_history_binding: None,
                target: None,
                view_size: TerminalSize::default(),
                size: TerminalSize::default(),
                pending_resize: None,
                pending_history_view_resize: None,
                snapshot: None,
                current_working_directory: None,
                status: None,
                last_snapshot_error: false,
                external_lease: None,
                transient: false,
                open_sftp_after_connect: false,
                snapshot_gate: SnapshotRequestGate::default(),
                snapshot_in_flight: None,
                snapshot_dirty: false,
            },
        );
        Ok(())
    }

    /// Retain the grid data measured during window creation before resource creation. This helps prevent the resolver from starting PTY with default dimensions after restoration.
    pub fn set_pending_size(
        &mut self,
        pane_id: &PaneId,
        size: TerminalSize,
    ) -> Result<(), WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.session_id.is_some()
            || !matches!(
                pane.phase,
                RuntimePanePhase::RestorePending | RuntimePanePhase::RestoreFailed
            )
        {
            return Err(WorkspaceRuntimeError::PaneNotRestorable);
        }
        pane.size = size;
        pane.view_size = size;
        Ok(())
    }

    /// Retain the complete recursive tree of the workspace to prevent new tabs or split panes from being downgraded to the default single pane layout.
    pub fn register_tab_layout(&mut self, tab_id: TabId, layout: TerminalLayoutNode) {
        self.layouts_by_tab.insert(tab_id, layout);
    }

    /// Query the current actual layout of this tab; if it is missing, the caller must display an error message, and the fallback cannot be combined into a single pane.
    pub fn tab_layout(&self, tab_id: &TabId) -> Option<&TerminalLayoutNode> {
        self.layouts_by_tab.get(tab_id)
    }

    /// The watcher is allowed to refresh only when the session is still bound to the same Ready pane. Old session events are rejected, and PaneId is used to track alternative resources.
    ///
    /// @author kongweiguang
    pub fn snapshot_session_is_current(&self, pane_id: &PaneId, session_id: &SessionId) -> bool {
        self.panes.get(pane_id).is_some_and(|pane| {
            pane.phase == RuntimePanePhase::Ready && pane.session_id.as_ref() == Some(session_id)
        })
    }

    /// Reconnecting may retain the SessionId, so it is necessary to revoke both the old snapshot
    /// tickets and the directory baseline simultaneously. The old frames can still be used for
    /// visual transition purposes. Only the current pane/session is accepted, to avoid clearing the
    /// directory that replaces the session due to late lifecycle events.
    ///
    /// @author kongweiguang
    pub fn invalidate_session_snapshot(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.phase != RuntimePanePhase::Ready || pane.session_id.as_ref() != Some(session_id) {
            return Ok(false);
        }
        pane.snapshot_gate.reset_for_session_change();
        pane.current_working_directory = None;
        pane.snapshot_in_flight = None;
        pane.snapshot_dirty = true;
        Ok(true)
    }

    /// The left-click inheritance only uses the metadata that has been confirmed for this
    /// generation. When there is no directory in the first frame, the caller is still allowed to
    /// use the startup parameters. Avoid using “dirty” or “resize” as gate operations, as this may
    /// interrupt the split pane function during normal window adjustments.
    ///
    /// @author kongweiguang
    pub fn pane_directory_is_current(&self, pane_id: &PaneId) -> bool {
        self.panes.get(pane_id).is_some_and(|pane| {
            pane.phase == RuntimePanePhase::Ready && pane.snapshot_gate.has_accepted_snapshot()
        })
    }

    /// Cancel the in-progress rendering generation before viewport scrolling and absolute navigation begin, to prevent old snapshot images from temporarily covering the new engine viewport.
    ///
    /// @author kongweiguang
    pub fn invalidate_snapshot_for_viewport_change(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if !runtime_pane_has_view_access(pane_id, pane)
            || pane.session_id.as_ref() != Some(session_id)
        {
            return Ok(false);
        }
        pane.snapshot_gate.invalidate();
        pane.snapshot_dirty = true;
        Ok(true)
    }

    /// Only request dirty snapshots in the Ready pane or the CloseFailed pane where historical tickets are carefully retained, to avoid duplicate RPC calls and errors.
    ///
    /// @author kongweiguang
    pub fn snapshot_needs_refresh(&self, pane_id: &PaneId) -> bool {
        self.panes.get(pane_id).is_some_and(|pane| {
            runtime_pane_has_view_access(pane_id, pane)
                && pane.snapshot_in_flight.is_none()
                && (pane.snapshot.is_none() || pane.snapshot_dirty)
        })
    }

    /// After closing and submitting a tab, the corresponding layout is removed, while the other panes remain active and in their original layout.
    pub fn remove_tab_layout(&mut self, tab_id: &TabId) {
        self.layouts_by_tab.remove(tab_id);
    }

    /// The lease is retained until the actual shutdown is completed, or the corresponding pane is explicitly removed. This ensures that the resource is properly managed throughout the process.
    pub fn set_resource_owner(
        &mut self,
        pane_id: &PaneId,
        lease: Option<ExternalTargetLease>,
        transient: bool,
    ) -> Result<(), WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        pane.external_lease = lease;
        pane.transient = transient;
        Ok(())
    }

    /// Associate the visibility of certain panes with specific actions, ensuring that asynchronous errors are only displayed in the relevant panes. This helps prevent errors from being shown in other panes.
    pub fn set_status(
        &mut self,
        pane_id: &PaneId,
        status: Option<SharedString>,
    ) -> Result<(), WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        pane.status = status;
        Ok(())
    }

    /// The single SFTP request after successful SSH registration; it can only be used once the session has reached the “Ready” state.
    pub fn set_open_sftp_after_connect(
        &mut self,
        pane_id: &PaneId,
        enabled: bool,
    ) -> Result<(), WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        pane.open_sftp_after_connect = enabled;
        Ok(())
    }

    /// The one-time follow-up notification has been removed. For repeated or delayed sessions, please note that SFTP cannot be opened again.
    pub fn take_open_sftp_after_connect(
        &mut self,
        pane_id: &PaneId,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        Ok(std::mem::take(&mut pane.open_sftp_after_connect))
    }

    /// Even if the creation of generations is no longer valid, the sessions that have not been closed will still be bound to the original pane, allowing users to try to clean them up again.
    pub fn retain_cleanup_session(
        &mut self,
        pane_id: &PaneId,
        session_id: SessionId,
        target: SessionTarget,
        size: TerminalSize,
        snapshot: Option<RenderSnapshot>,
        status: SharedString,
    ) -> Result<(), WorkspaceRuntimeError> {
        if self.pane_by_session.contains_key(&session_id) {
            return Err(WorkspaceRuntimeError::DuplicateSession);
        }
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.session_id.is_some() {
            return Err(WorkspaceRuntimeError::SessionMismatch);
        }
        pane.session_id = Some(session_id.clone());
        pane.retired_history_binding = None;
        pane.target = Some(target);
        pane.size = size;
        pane.view_size = size;
        pane.pending_history_view_resize = None;
        pane.snapshot = snapshot;
        pane.status = Some(status);
        pane.phase = RuntimePanePhase::CloseFailed;
        pane.snapshot_gate.invalidate();
        self.pane_by_session.insert(session_id, pane_id.clone());
        Ok(())
    }

    /// Failed blank candidates can only be discarded directly when there are no sessions or orphan
    /// owners. Closing, canceling, and creating new terminals will all trigger the same judgment,
    /// ensuring that no resource owner is overlooked.
    ///
    /// @author kongweiguang
    pub fn has_no_session_or_orphan(&self, pane_id: &PaneId) -> bool {
        self.session_for_pane(pane_id).is_none()
            && self.orphan_cleanup_for_pane(pane_id).next().is_none()
    }

    /// The close operation failed, but the pane is no longer part of any submitted layout. The
    /// remaining session/target/snapshot data is handed over to the orphan cleanup owner. First,
    /// remove the pane mapping before registering it, to avoid permanently occupying resources due
    /// to invisible failed pending states. Only those with the status “CloseFailed” and whose
    /// sessions are still accurately mapped to the pane are accepted for closing.
    ///
    /// @author kongweiguang
    pub fn move_close_failed_pane_to_orphan_cleanup(
        &mut self,
        pane_id: &PaneId,
        status: SharedString,
    ) -> Result<SessionId, WorkspaceRuntimeError> {
        let input = {
            let pane = self
                .panes
                .get(pane_id)
                .ok_or(WorkspaceRuntimeError::PaneMissing)?;
            if pane.phase != RuntimePanePhase::CloseFailed {
                return Err(WorkspaceRuntimeError::PaneNotReady);
            }
            let session_id = pane
                .session_id
                .clone()
                .ok_or(WorkspaceRuntimeError::PaneNotReady)?;
            if self.pane_by_session.get(&session_id) != Some(pane_id)
                || self.orphan_cleanup.contains_key(&session_id)
            {
                return Err(WorkspaceRuntimeError::SessionMismatch);
            }
            OrphanCleanupInput {
                tab_id: pane.tab_id.clone(),
                pane_id: pane_id.clone(),
                session_id,
                target: pane
                    .target
                    .clone()
                    .ok_or(WorkspaceRuntimeError::SessionMismatch)?,
                size: pane.size,
                snapshot: pane.snapshot.clone(),
                status,
                external_lease: pane.external_lease.clone(),
                transient: pane.transient,
            }
        };
        let session_id = input.session_id.clone();
        self.panes.remove(pane_id);
        self.pane_by_session.remove(&session_id);
        self.retain_orphan_cleanup(input)?;
        Ok(session_id)
    }

    /// The actual owner remains intact even when the pane is replaced or removed. The DTO is received based on the value provided, and both the lease and status fields retain their original ownership.
    ///
    /// @author kongweiguang
    pub fn retain_orphan_cleanup(
        &mut self,
        input: OrphanCleanupInput,
    ) -> Result<(), WorkspaceRuntimeError> {
        let OrphanCleanupInput {
            tab_id,
            pane_id,
            session_id,
            target,
            size,
            snapshot,
            status,
            external_lease,
            transient,
        } = input;
        if self.pane_by_session.contains_key(&session_id)
            || self.orphan_cleanup.contains_key(&session_id)
        {
            return Err(WorkspaceRuntimeError::DuplicateSession);
        }
        let entry = OrphanCleanupSession {
            tab_id,
            pane_id,
            session_id: session_id.clone(),
            target,
            size,
            snapshot,
            status,
            external_lease,
            transient,
            cleanup_generation: 0,
            cleanup_in_flight: false,
        };
        self.orphan_cleanup.insert(session_id, entry);
        Ok(())
    }

    /// When the persistence of the new tab fails, the atomic transfer is initiated to the Ready
    /// owner, preventing sessions without a tab from losing the opportunity for retry cleanup. Only
    /// precise session mapping, valid targets, and single-pane layouts are allowed to avoid
    /// accidentally removing existing or split-pane resources.
    ///
    /// @author kongweiguang
    pub fn move_ready_pane_to_orphan_cleanup(
        &mut self,
        pane_id: &PaneId,
        status: SharedString,
    ) -> Result<SessionId, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.phase != RuntimePanePhase::Ready {
            return Err(WorkspaceRuntimeError::PaneNotReady);
        }
        let session_id = pane
            .session_id
            .clone()
            .ok_or(WorkspaceRuntimeError::PaneNotReady)?;
        let target = pane
            .target
            .clone()
            .ok_or(WorkspaceRuntimeError::SessionMismatch)?;
        if self.pane_by_session.get(&session_id) != Some(pane_id)
            || pane
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.session_id != session_id)
        {
            return Err(WorkspaceRuntimeError::SessionMismatch);
        }
        if self.orphan_cleanup.contains_key(&session_id) {
            return Err(WorkspaceRuntimeError::DuplicateSession);
        }
        let layout = self
            .layouts_by_tab
            .get(&pane.tab_id)
            .ok_or(WorkspaceRuntimeError::InvalidSnapshot)?;
        if !layout.contains_pane(pane_id) || layout.pane_ids().len() != 1 {
            return Err(WorkspaceRuntimeError::InvalidSnapshot);
        }

        // All verification steps that could lead to failure are completed before resources are taken away. The following synchronization change will transfer the unique owner from one object to another.
        let owner = self
            .panes
            .remove(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        self.pane_by_session.remove(&session_id);
        self.layouts_by_tab.remove(&owner.tab_id);
        self.orphan_cleanup.insert(
            session_id.clone(),
            OrphanCleanupSession {
                tab_id: owner.tab_id,
                pane_id: pane_id.clone(),
                session_id: session_id.clone(),
                target,
                size: owner.size,
                snapshot: owner.snapshot,
                status,
                external_lease: owner.external_lease,
                transient: owner.transient,
                cleanup_generation: 0,
                cleanup_in_flight: false,
            },
        );
        Ok(session_id)
    }

    /// To reserve a cleanup for the precise session ID; generation and in-flight gate prevent double clicks and late receipt strings from affecting the owner.
    pub fn begin_orphan_cleanup(
        &mut self,
        session_id: &SessionId,
        status: SharedString,
    ) -> Result<u64, WorkspaceRuntimeError> {
        let owner = self
            .orphan_cleanup
            .get_mut(session_id)
            .ok_or(WorkspaceRuntimeError::OrphanCleanupMissing)?;
        if owner.cleanup_in_flight {
            return Err(WorkspaceRuntimeError::OrphanCleanupInProgress);
        }
        let generation = owner
            .cleanup_generation
            .checked_add(1)
            .ok_or(WorkspaceRuntimeError::OrphanCleanupGenerationExhausted)?;
        owner.cleanup_generation = generation;
        owner.cleanup_in_flight = true;
        owner.status = status;
        Ok(generation)
    }

    /// Only after receiving a clear success ACK will the generation be released, along with its owner and external lease.
    pub fn finish_orphan_cleanup(
        &mut self,
        session_id: &SessionId,
        generation: u64,
    ) -> Option<OrphanCleanupSession> {
        let owner = self.orphan_cleanup.get(session_id)?;
        if !owner.cleanup_in_flight || owner.cleanup_generation != generation {
            return None;
        }
        self.orphan_cleanup.remove(session_id)
    }

    /// When a failure occurs or the executor cancels the operation, it can be restored to a retryable state. The original session ID, target, and lease owner are retained.
    pub fn fail_orphan_cleanup(
        &mut self,
        session_id: &SessionId,
        generation: u64,
        status: SharedString,
    ) -> bool {
        let Some(owner) = self.orphan_cleanup.get_mut(session_id) else {
            return false;
        };
        if !owner.cleanup_in_flight || owner.cleanup_generation != generation {
            return false;
        }
        owner.cleanup_in_flight = false;
        owner.status = status;
        true
    }

    /// Return all sessions that have been detached from their original panes but still need to be cleaned up. This allows the Root to obtain clear information about these sessions and provide opportunities for retrying them.
    pub fn orphan_cleanup_sessions(
        &self,
    ) -> impl Iterator<Item = (&SessionId, &OrphanCleanupSession)> {
        self.orphan_cleanup.iter()
    }

    /// Query the orphan owner based on the stable session ID. If no such owner exists, no alternative resources will be attempted to be allocated from the active pool.
    pub fn orphan_cleanup(&self, session_id: &SessionId) -> Option<&OrphanCleanupSession> {
        self.orphan_cleanup.get(session_id)
    }

    /// Query the cleanup owner using the original tab. If the process is terminated, do not attempt to bind any delayed sessions to a new tab with the same ID.
    pub fn orphan_cleanup_for_tab(
        &self,
        tab_id: &TabId,
    ) -> impl Iterator<Item = (&SessionId, &OrphanCleanupSession)> {
        self.orphan_cleanup
            .iter()
            .filter(move |(_, owner)| &owner.tab_id == tab_id)
    }

    /// Query the cleanup owner based on the original pane. Allow the pane to display the failure result and retry the operation. Close the pane if necessary.
    pub fn orphan_cleanup_for_pane(
        &self,
        pane_id: &PaneId,
    ) -> impl Iterator<Item = (&SessionId, &OrphanCleanupSession)> {
        self.orphan_cleanup
            .iter()
            .filter(move |(_, owner)| &owner.pane_id == pane_id)
    }

    /// Return to the temporary tab/pane identity for saving projection filters in the workspace, without storing the temporary targets in the persistent model.
    pub fn transient_ids(
        &self,
    ) -> (
        std::collections::BTreeSet<TabId>,
        std::collections::BTreeSet<PaneId>,
    ) {
        let panes = self
            .panes
            .iter()
            .filter(|(_, pane)| pane.transient)
            .map(|(pane_id, _)| pane_id.clone())
            .collect::<std::collections::BTreeSet<_>>();
        let tabs = self
            .layouts_by_tab
            .iter()
            .filter(|(_, layout)| {
                let pane_ids = layout.pane_ids();
                !pane_ids.is_empty() && pane_ids.iter().all(|pane_id| panes.contains(pane_id))
            })
            .map(|(tab_id, _)| tab_id.clone())
            .collect();
        (tabs, panes)
    }

    /// When binding a real session, clear the directory cache of the previous instance to prevent
    /// reusing the same PaneId and assigning the old directory to new connections. Retry keeping
    /// the original PaneId, but prohibit duplicate sessions from occupying it; new sessions will
    /// not use the old snapshot incremental baseline.
    ///
    /// @author kongweiguang
    pub fn install_session(
        &mut self,
        pane_id: &PaneId,
        session_id: SessionId,
        target: SessionTarget,
        size: TerminalSize,
    ) -> Result<(), WorkspaceRuntimeError> {
        if self.pane_by_session.contains_key(&session_id) {
            return Err(WorkspaceRuntimeError::DuplicateSession);
        }
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if !matches!(
            pane.phase,
            RuntimePanePhase::RestorePending | RuntimePanePhase::RestoreFailed
        ) {
            return Err(WorkspaceRuntimeError::PaneNotRestorable);
        }
        pane.session_id = Some(session_id.clone());
        pane.retired_history_binding = None;
        pane.target = Some(target);
        pane.size = size;
        pane.view_size = size;
        pane.pending_resize = None;
        pane.pending_history_view_resize = None;
        pane.snapshot = None;
        pane.current_working_directory = None;
        pane.status = None;
        pane.last_snapshot_error = false;
        pane.phase = RuntimePanePhase::Ready;
        pane.snapshot_gate.reset_for_session_change();
        pane.snapshot_in_flight = None;
        pane.snapshot_dirty = true;
        self.pane_by_session.insert(session_id, pane_id.clone());
        Ok(())
    }

    /// Save the explicitly parsed target before establishing the connection. This ensures that if the connection fails, the system can still retry using the original target.
    pub fn set_restore_target(
        &mut self,
        pane_id: &PaneId,
        target: SessionTarget,
    ) -> Result<(), WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if !matches!(
            pane.phase,
            RuntimePanePhase::RestorePending | RuntimePanePhase::RestoreFailed
        ) || pane.session_id.is_some()
        {
            return Err(WorkspaceRuntimeError::PaneNotRestorable);
        }
        pane.target = Some(target);
        Ok(())
    }

    /// The first frame and subsequent snapshots share the same identity and revision gate. Only after acceptance will the directory metadata of the instance be cached.
    ///
    /// @author kongweiguang
    pub fn accept_initial_snapshot(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
        snapshot: RenderSnapshot,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.phase != RuntimePanePhase::Ready
            || pane.session_id.as_ref() != Some(session_id)
            || snapshot.session_id != *session_id
            || snapshot.size != pane.view_size
        {
            return Ok(false);
        }
        let (token, _) = pane.snapshot_gate.begin();
        if !pane.snapshot_gate.accept(token, snapshot.revision) {
            return Ok(false);
        }
        pane.current_working_directory = snapshot.current_working_directory.clone();
        pane.snapshot = Some(snapshot);
        pane.last_snapshot_error = false;
        pane.snapshot_in_flight = None;
        pane.snapshot_dirty = false;
        Ok(true)
    }

    /// If creating the target fails, the pane and original target will still be retained. This allows the renderer to display the failure status, and users can explicitly attempt to retry the operation.
    pub fn mark_restore_failed(&mut self, pane_id: &PaneId) -> Result<(), WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.session_id.is_some() {
            return Err(WorkspaceRuntimeError::PaneNotRestorable);
        }
        pane.phase = RuntimePanePhase::RestoreFailed;
        pane.snapshot = None;
        pane.snapshot_gate.invalidate();
        Ok(())
    }

    /// Only those empty panes that fail to match exactly are reset to be measured again. The connection targets and resource ownership remain as they were before the operation.
    ///
    /// Root must also verify the operation entry, cancellation/delayed closure, and orphan owner
    /// before calling the function. No sessions should be created, no IO operations should be
    /// initiated, and window-level errors should not be cleared. This prevents users from retrying
    /// unnecessarily, as if the previous resource operations were successful.
    /// @author kongweiguang
    pub fn rearm_failed_split_for_measurement(
        &mut self,
        tab_id: &TabId,
        expected_pane: &WorkspaceSessionPane,
    ) -> Result<(), WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(&expected_pane.id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.tab_id != *tab_id
            || pane.persisted != *expected_pane
            || pane.phase != RuntimePanePhase::RestoreFailed
            || pane.session_id.is_some()
        {
            return Err(WorkspaceRuntimeError::PaneNotRestorable);
        }

        pane.phase = RuntimePanePhase::RestorePending;
        pane.status = None;
        Ok(())
    }

    /// Queuing is only performed when the actual dimensions differ, and there are no identical requests available. This prevents unnecessary redrawing and resizing of the canvas.
    pub fn resize_needs_enqueue(
        &self,
        pane_id: &PaneId,
        size: TerminalSize,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.phase != RuntimePanePhase::Ready || pane.session_id.is_none() {
            return Err(WorkspaceRuntimeError::PaneNotReady);
        }
        Ok(pane.size != size && pane.pending_resize != Some(size))
    }

    /// The historical canvas is only reindexed based on the engine view’s dimensions. If there are multiple targets in transit at the same time, they can be queued to revert to a earlier version of their dimensions.
    ///
    /// @author kongweiguang
    pub fn history_view_resize_needs_enqueue(
        &self,
        pane_id: &PaneId,
        size: TerminalSize,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if !runtime_pane_has_view_access(pane_id, pane) || pane.session_id.is_none() {
            return Err(WorkspaceRuntimeError::PaneNotReady);
        }
        Ok(pane.pending_history_view_resize != Some(size)
            && (pane.view_size != size || pane.pending_history_view_resize.is_some()))
    }

    /// Read-only grid adjustments that have been recorded and assigned to the team are now available. These adjustments are independent of the pending ACKs in live PTY. They can be canceled individually when the feature is turned off.
    ///
    /// @author kongweiguang
    pub fn mark_history_view_resize_pending(
        &mut self,
        pane_id: &PaneId,
        size: TerminalSize,
    ) -> Result<(), WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if !runtime_pane_has_view_access(pane_id, pane) || pane.session_id.is_none() {
            return Err(WorkspaceRuntimeError::PaneNotReady);
        }
        pane.pending_history_view_resize = Some(size);
        Ok(())
    }

    /// The snapshot is updated only after the read-only view resizing is successful, ensuring that the actual PTY size and the persistent workspace state are retained.
    ///
    /// @author kongweiguang
    pub fn complete_history_view_resize(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
        size: TerminalSize,
        succeeded: bool,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if !runtime_pane_has_view_access(pane_id, pane)
            || pane.session_id.as_ref() != Some(session_id)
        {
            return Ok(false);
        }
        if succeeded && pane.view_size != size {
            pane.view_size = size;
            pane.snapshot = None;
            pane.snapshot_gate.invalidate();
            pane.snapshot_dirty = true;
        }
        if pane.pending_history_view_resize == Some(size) {
            pane.pending_history_view_resize = None;
        }
        Ok(true)
    }

    /// Records the sizes that have been accepted to enter the session FIFO. Values that have not yet received a PTY ACK are not considered to be confirmed.
    pub fn mark_resize_pending(
        &mut self,
        pane_id: &PaneId,
        size: TerminalSize,
    ) -> Result<(), WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.phase != RuntimePanePhase::Ready || pane.session_id.is_none() {
            return Err(WorkspaceRuntimeError::PaneNotReady);
        }
        pane.pending_resize = Some(size);
        Ok(())
    }

    /// The session retirement removes the PTY resize markers that are not acknowledged, and cannot treat the old writer as still pending confirmation.
    ///
    /// @author kongweiguang
    pub fn clear_pending_transport_resize_after_exit(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.phase != RuntimePanePhase::Ready || pane.session_id.as_ref() != Some(session_id) {
            return Ok(false);
        }
        pane.pending_resize = None;
        Ok(true)
    }

    /// When the queue members retire, their historical sizes are reset to the actual sizes of the items that are still in transit. This prevents any previously removed items from causing permanent blockages or rearrangements in the queue.
    ///
    /// @author kongweiguang
    pub fn reset_pending_history_view_resize_after_queue_cancel(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
        in_flight_size: Option<TerminalSize>,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if !runtime_pane_has_view_access(pane_id, pane)
            || pane.session_id.as_ref() != Some(session_id)
        {
            return Ok(false);
        }
        pane.pending_history_view_resize = in_flight_size;
        Ok(true)
    }

    /// Submit the pane size based on the actual RPC confirmation. After resizing, retain the last frame for rendering the transition until the new grid snapshot is available.
    ///
    /// The old frames serve only as temporary content for visual continuity. The snapshot generation remains invalid, and the size restrictions of the gate prevent the use of the old receipts. This helps avoid situations where the system reverts to the previous placeholder or misidentifies the old grid.
    ///
    /// @author kongweiguang
    pub fn complete_resize(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
        size: TerminalSize,
        succeeded: bool,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.phase != RuntimePanePhase::Ready || pane.session_id.as_ref() != Some(session_id) {
            return Ok(false);
        }
        if succeeded {
            let view_grid_changed = pane.view_size != size;
            pane.size = size;
            pane.view_size = size;
            if view_grid_changed {
                pane.snapshot_gate.invalidate();
                pane.snapshot_dirty = true;
            }
        }
        if pane.pending_resize == Some(size) {
            pane.pending_resize = None;
        }
        Ok(true)
    }

    /// Each pane tracks snapshot requests separately; changes during transit are merged together. Concurrent snapshot RPC operations for the same pane are prohibited.
    ///
    /// @author kongweiguang
    pub fn begin_snapshot(
        &mut self,
        pane_id: &PaneId,
    ) -> Result<
        Option<(SessionId, SnapshotRequestToken, RenderSnapshotRequest)>,
        WorkspaceRuntimeError,
    > {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if !runtime_pane_has_view_access(pane_id, pane) {
            return Err(WorkspaceRuntimeError::PaneNotReady);
        }
        let session_id = pane
            .session_id
            .clone()
            .ok_or(WorkspaceRuntimeError::PaneNotReady)?;

        if pane.snapshot_in_flight.is_some() {
            pane.snapshot_dirty = true;
            return Ok(None);
        }

        let (token, request) = pane.snapshot_gate.begin();
        pane.snapshot_dirty = false;
        pane.snapshot_in_flight = Some(InFlightSnapshot {
            session_id: session_id.clone(),
            token,
        });
        Ok(Some((session_id, token, request)))
    }

    /// The output can arrive before the asynchronous view binding does. It’s important to keep
    /// track of any “dirty” state and wait for the binding to be resolved properly, so as to avoid
    /// losing any frames due to one-time outputs. Closures without any historical records, or those
    /// marked as “CloseFailed”, do not need to be rescheduled. Additionally, the bindings must
    /// belong to the current tab/pane/session.
    ///
    /// @author kongweiguang
    pub fn prepare_bound_snapshot(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        binding: Option<&UiSessionBinding>,
    ) -> bool {
        let Some(pane) = self.panes.get_mut(pane_id) else {
            return false;
        };
        if &pane.tab_id != tab_id || !runtime_pane_has_view_access(pane_id, pane) {
            return false;
        }
        let Some(binding) = binding else {
            pane.snapshot_dirty = true;
            return false;
        };
        ui_binding_matches_runtime_pane(pane_id, pane, binding)
            && (pane.phase == RuntimePanePhase::Ready
                || pane.retired_history_binding.as_ref() == Some(binding))
    }

    /// The hidden or uninstalled panels only record data related to “dirty” states. Once they are restored to visible state and properly bound, the engine will read the current viewport information.
    ///
    /// @author kongweiguang
    pub fn defer_snapshot(&mut self, pane_id: &PaneId) -> Result<(), WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if !runtime_pane_has_view_access(pane_id, pane) {
            return Err(WorkspaceRuntimeError::PaneNotReady);
        }
        pane.snapshot_dirty = true;
        Ok(())
    }

    /// Determine whether to retry the ongoing request or not. If it fails, keep the state as “dirty” until a explicit retry or new opportunity becomes available.
    ///
    /// @author kongweiguang
    pub fn finish_snapshot_request(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
        token: SnapshotRequestToken,
        accepted: bool,
        allow_follow_up: bool,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        let matches_current = pane
            .snapshot_in_flight
            .as_ref()
            .is_some_and(|request| request.session_id == *session_id && request.token == token);
        if !matches_current {
            return Ok(false);
        }

        let had_pending_changes = pane.snapshot_dirty;
        pane.snapshot_in_flight = None;
        if !accepted {
            pane.snapshot_dirty = true;
        }
        if allow_follow_up
            && had_pending_changes
            && pane.snapshot_dirty
            && runtime_pane_has_view_access(pane_id, pane)
            && pane.session_id.as_ref() == Some(session_id)
        {
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Only snapshots that are valid in terms of session, size, generation, and revision are
    /// accepted. Old receipts cannot be used to change the directory. The directory is cached with
    /// the current engine snapshot and remains intact even during resizing. However, this does not
    /// trigger any persistence or re-binding of the Agent.
    ///
    /// @author kongweiguang
    pub fn accept_snapshot(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
        token: SnapshotRequestToken,
        snapshot: RenderSnapshot,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.session_id.as_ref() != Some(session_id) || snapshot.session_id != *session_id {
            return Ok(false);
        }
        if !runtime_pane_has_view_access(pane_id, pane) || snapshot.size != pane.view_size {
            return Ok(false);
        }
        if !pane.snapshot_gate.accept(token, snapshot.revision) {
            return Ok(false);
        }
        pane.current_working_directory = snapshot.current_working_directory.clone();
        pane.snapshot = Some(snapshot);
        pane.last_snapshot_error = false;
        Ok(true)
    }

    /// Failure must also match the currently in-transit token to avoid old-generation errors contaminating new requests. Similar to binding failure waiting events, only after a new generation is completed can the issue be resolved.
    ///
    /// @author kongweiguang
    pub fn mark_snapshot_failed(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
        token: SnapshotRequestToken,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.session_id.as_ref() != Some(session_id)
            || !runtime_pane_has_view_access(pane_id, pane)
            || !pane
                .snapshot_in_flight
                .as_ref()
                .is_some_and(|request| request.session_id == *session_id && request.token == token)
        {
            return Ok(false);
        }
        pane.last_snapshot_error = true;
        pane.snapshot_dirty = true;
        Ok(true)
    }

    /// The marker indicates that the operation is currently being performed, but the mapping remains intact. If the operation fails, the same session can be resumed without having to start the process anew.
    pub fn begin_close(&mut self, pane_id: &PaneId) -> Result<SessionId, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if !matches!(
            pane.phase,
            RuntimePanePhase::Ready | RuntimePanePhase::CloseFailed
        ) {
            return Err(WorkspaceRuntimeError::PaneNotReady);
        }
        let session_id = pane
            .session_id
            .clone()
            .ok_or(WorkspaceRuntimeError::PaneNotReady)?;
        pane.phase = RuntimePanePhase::Closing;
        pane.pending_resize = None;
        pane.pending_history_view_resize = None;
        pane.snapshot_gate.invalidate();
        pane.snapshot_in_flight = None;
        pane.snapshot_dirty = false;
        Ok(session_id)
    }

    /// When a close error occurs, keep the SessionId and snapshot. The interface will display the failure message, and you can request a real close again.
    pub fn mark_close_failed(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.session_id.as_ref() != Some(session_id) || pane.phase != RuntimePanePhase::Closing {
            return Ok(false);
        }
        pane.phase = RuntimePanePhase::CloseFailed;
        Ok(true)
    }

    /// After the user explicitly chooses to keep the terminated terminal running, that session must
    /// be restored to a interactive state. Only those sessions that still have active connections
    /// can be closed successfully. It is important to avoid treating panes that have lost their
    /// resources as being in a “Ready” state.
    ///
    /// @author kongweiguang
    pub fn keep_close_failed_pane(&mut self, pane_id: &PaneId) -> bool {
        let Some(pane) = self.panes.get_mut(pane_id) else {
            return false;
        };
        if pane.phase != RuntimePanePhase::CloseFailed || pane.session_id.is_none() {
            return false;
        }
        pane.phase = RuntimePanePhase::Ready;
        // If the attempt to close fails, a message stating “Please try again” will continue to appear. Users have explicitly requested that this feature be disabled, to avoid any potential confusion or accidental clicks.
        pane.status = None;
        true
    }

    /// Records the exact UI binding only on natural retirement, so close failure cannot invent history access.
    ///
    /// @author kongweiguang
    pub fn retire_history_binding(&mut self, pane_id: &PaneId, binding: UiSessionBinding) -> bool {
        let Some(pane) = self.panes.get_mut(pane_id) else {
            return false;
        };
        if pane.phase != RuntimePanePhase::Ready
            || !ui_binding_matches_runtime_pane(pane_id, pane, &binding)
        {
            return false;
        }
        pane.retired_history_binding = Some(binding);
        true
    }

    /// Checks the frozen view identity without treating CloseFailed as input or transport ownership.
    ///
    /// @author kongweiguang
    pub fn retired_history_binding_matches(
        &self,
        pane_id: &PaneId,
        binding: &UiSessionBinding,
    ) -> bool {
        self.panes
            .get(pane_id)
            .is_some_and(|pane| retired_history_binding_matches(pane_id, pane, binding))
    }

    /// CloseFailed gains view access only when its retained ticket exactly matches this binding.
    ///
    /// @author kongweiguang
    pub fn close_failed_history_binding_matches(
        &self,
        pane_id: &PaneId,
        binding: &UiSessionBinding,
    ) -> bool {
        self.panes.get(pane_id).is_some_and(|pane| {
            pane.phase == RuntimePanePhase::CloseFailed
                && retired_history_binding_matches(pane_id, pane, binding)
        })
    }

    /// Only when the actual close operation is successful will the resources in the running state be removed. Whether to delete the persistent layout or not is determined by the controller separately.
    pub fn remove_closed_session(
        &mut self,
        pane_id: &PaneId,
        session_id: &SessionId,
    ) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get_mut(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.session_id.as_ref() != Some(session_id) || pane.phase != RuntimePanePhase::Closing {
            return Ok(false);
        }
        self.pane_by_session.remove(session_id);
        self.panes.remove(pane_id);
        Ok(true)
    }

    /// After the pane layout is closed, its placeholder will be deleted during runtime. If it fails, the real close must be resolved first.
    pub fn remove_empty_pane(&mut self, pane_id: &PaneId) -> Result<bool, WorkspaceRuntimeError> {
        let pane = self
            .panes
            .get(pane_id)
            .ok_or(WorkspaceRuntimeError::PaneMissing)?;
        if pane.session_id.is_some() || pane.phase == RuntimePanePhase::Closing {
            return Err(WorkspaceRuntimeError::PaneNotReady);
        }
        self.panes.remove(pane_id);
        Ok(true)
    }

    /// Returns the currently immutable projection of the pane, which is used by Root to create WorkspaceRender. No caching of entities or snapshots is performed in the controller.
    pub fn panes(&self) -> impl Iterator<Item = (&PaneId, &RuntimeTerminalPane)> {
        self.panes.iter()
    }

    /// Operating in read-only mode based on the pane identity. The root view is used to generate the renderer projection, without copying any session mappings.
    pub fn pane(&self, pane_id: &PaneId) -> Option<&RuntimeTerminalPane> {
        self.panes.get(pane_id)
    }

    /// Find the panel that contains the running session. Avoid guessing the target by relying on the active tab.
    pub fn pane_for_session(&self, session_id: &SessionId) -> Option<&PaneId> {
        self.pane_by_session.get(session_id)
    }

    /// The SessionId is obtained through the "Pane" section; the "Pending/Failed" section returns None without falling back to other terminals.
    pub fn session_for_pane(&self, pane_id: &PaneId) -> Option<&SessionId> {
        self.panes.get(pane_id)?.session_id.as_ref()
    }
}

/// Verifies the frozen binding's pane, tab, and session identity before it is stored or reused.
///
/// @author kongweiguang
fn ui_binding_matches_runtime_pane(
    pane_id: &PaneId,
    pane: &RuntimeTerminalPane,
    binding: &UiSessionBinding,
) -> bool {
    pane.session_id.as_ref() == Some(&binding.session_id)
        && binding.owner
            == (SessionOwner::Ui {
                tab_id: pane.tab_id.clone(),
                pane_id: pane_id.clone(),
            })
}

/// Checks that a pane still owns its naturally retired exact history binding.
///
/// @author kongweiguang
fn retired_history_binding_matches(
    pane_id: &PaneId,
    pane: &RuntimeTerminalPane,
    binding: &UiSessionBinding,
) -> bool {
    pane.retired_history_binding.as_ref() == Some(binding)
        && ui_binding_matches_runtime_pane(pane_id, pane, binding)
}

/// Read-only pane history remains available after close failure only with the exact naturally retired ticket.
///
/// @author kongweiguang
fn runtime_pane_has_view_access(pane_id: &PaneId, pane: &RuntimeTerminalPane) -> bool {
    pane.phase == RuntimePanePhase::Ready
        || (pane.phase == RuntimePanePhase::CloseFailed
            && pane
                .retired_history_binding
                .as_ref()
                .is_some_and(|binding| ui_binding_matches_runtime_pane(pane_id, pane, binding)))
}

impl Default for WorkspaceRuntime {
    /// When there is no valid session document, an empty mapping is used as a starting point. The results of Missing/Loaded use cases are then explicitly loaded by Root.
    fn default() -> Self {
        Self {
            panes: HashMap::new(),
            pane_by_session: HashMap::new(),
            layouts_by_tab: HashMap::new(),
            orphan_cleanup: HashMap::new(),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_workspace_runtime.rs"]
mod tests;

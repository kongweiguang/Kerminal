//! Isolate the terminal tool's asynchronous notifications based on the actual owner of the Pane/Agent.
//!
//! @author kongweiguang

use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use gpui_kit::{App, Context, Entity, EntityId, Task, Window};
use kerminal_application::{
    AppError, PublicErrorCode,
    sessions::{
        UiSessionBinding, UiTerminalSearchCommitGate, UiTerminalSearchRequest,
        UiTerminalSearchViewport,
    },
};
use kerminal_domain::{
    identity::{PaneId, SessionId},
    sessions::SessionOwner,
};
use kerminal_terminal::snapshot::{SelectionViewport, TerminalSearchRequest, TerminalSelection};
use tokio_util::sync::CancellationToken;

use crate::features::terminal_tools::{TerminalToolsEvent, TerminalToolsView};

use super::RootView;

/// The owner of the tool request includes the stable view identity and resource generation, to prevent late results from being applied to the reused Pane.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct TerminalToolsOwner {
    pub(super) source_id: EntityId,
    pub(super) session_id: SessionId,
    scope: TerminalToolsOwnerScope,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum TerminalToolsOwnerScope {
    Workspace { pane_id: PaneId, generation: u64 },
    Agent { generation: u64 },
}

/// Terminal operations that can be canceled or serialized independently within the same view.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum TerminalToolsRequestKind {
    Search,
    Selection,
    SelectionAnchor,
    Copy,
    Broadcast,
    LogMutation,
    LogRead,
}

/// The generation of each request and the source snapshot must match simultaneously for asynchronous replays to be possible.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct TerminalToolsRequest {
    pub(super) owner: TerminalToolsOwner,
    kind: TerminalToolsRequestKind,
    generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TerminalToolsRequestPolicy {
    /// The new read/select replaces the old request; discarding a GPUI task will trigger the cancellation of the executor’s tasks.
    ReplaceCancellable,
    /// Repeated state changes are prohibited before a definitive result is determined for the log startup/stop process.
    RejectWhileRunning,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct RequestKey {
    source_id: EntityId,
    kind: TerminalToolsRequestKind,
}

struct ActiveRequest {
    owner: TerminalToolsOwner,
    generation: u64,
    correlation: Option<u64>,
    gesture_id: Option<u64>,
    cancellable: bool,
    running: bool,
    cancellation: Option<CancellationToken>,
    search_commit_gate: Option<UiTerminalSearchCommitGate>,
    selection_ack: Option<SelectionAcknowledgement>,
    _task: Option<Task<()>>,
}

/// Bind the evidence related to selecting endpoints, handling gestures, and generating coordinates into a single event packet. This helps prevent missing or incorrect transmission of these elements during the entry process.
struct TerminalSelectionUpdate {
    selection: Option<TerminalSelection>,
    gesture_id: Option<u64>,
    started: bool,
    finalized: bool,
    expected_revision: Option<u64>,
    viewport: Option<SelectionViewport>,
}

/// Using atomic results along with one-time cancellation mechanisms helps prevent UI crates from requiring a second set of asynchronous channels.
#[derive(Clone)]
struct SelectionAcknowledgement {
    result: Arc<AtomicU8>,
    completed: CancellationToken,
}

impl SelectionAcknowledgement {
    /// Still in the process of creation; independent cancellation mechanism ensures that waiters don’t need to continuously poll for updates.
    fn new() -> Self {
        Self {
            result: Arc::new(AtomicU8::new(0)),
            completed: CancellationToken::new(),
        }
    }

    /// Use the single result to wake up all those waiting for action. In the final state, the order of writing matters; choices that have already been accepted should not be replaced or changed into rejections due to subsequent modifications or closures.
    ///
    /// Canceling or disabling still allows for the rejection of those waiting who have not received
    /// a service confirmation. Once-accepted indicates that the selection has been truly recorded
    /// in the engine. Late cancellations cannot overturn this fact; otherwise, Copy will falsely
    /// report “unconfirmed” when the option is still available.
    fn finish(&self, accepted: bool) {
        let _ = self.result.compare_exchange(
            0,
            if accepted { 1 } else { 2 },
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.completed.cancel();
    }

    /// Reads the confirmed or rejected final states; a value of zero indicates that the service has not yet returned any results.
    fn result(&self) -> Option<bool> {
        match self.result.load(Ordering::Acquire) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    /// Wait for the service to send a response or for the caller to cancel it, to avoid reading the text selected in the previous round.
    async fn wait(&self, cancellation: CancellationToken) -> Result<(), AppError> {
        let result = cancellation
            .run_until_cancelled(async {
                if self.result().is_none() {
                    self.completed.cancelled().await;
                }
                self.result()
            })
            .await;
        match result.flatten() {
            Some(true) => Ok(()),
            Some(false) => Err(AppError::cancelled("终端选择尚未被服务端确认")),
            None => Err(AppError::cancelled("复制终端选择已取消")),
        }
    }
}

/// Root holds a unique runtime instance. Each source and operation can maintain at most one supervised UI task.
#[derive(Default)]
pub(super) struct TerminalToolsRuntime {
    next_generation: u64,
    active: HashMap<RequestKey, ActiveRequest>,
    /// Each time a selected ACK is approved, it raises the water level by one unit. This value is deleted along with the corresponding entry. As a result, the old water level will never match the new ACK.
    confirmed_selection_present: HashMap<TerminalToolsOwner, u64>,
    next_selection_confirmation: u64,
}

impl TerminalToolsRuntime {
    /// Create the identity for this round of requests. Only queries that can be canceled should be replaced by new requests. The log status must be converged before any changes are made.
    pub(super) fn begin(
        &mut self,
        owner: TerminalToolsOwner,
        kind: TerminalToolsRequestKind,
        correlation: Option<u64>,
        policy: TerminalToolsRequestPolicy,
    ) -> Option<TerminalToolsRequest> {
        self.begin_with_gesture_id(owner, kind, correlation, policy, None)
    }

    /// Bind the drag request to the generation, and have the new anchor atom replace the old
    /// endpoint, to avoid missing cross-kind cleanup by the caller. Anchor ACK is not affected by
    /// the replacement caused by the same gesture; the new MouseDown event cancels the previous
    /// endpoint.
    fn begin_with_gesture_id(
        &mut self,
        owner: TerminalToolsOwner,
        kind: TerminalToolsRequestKind,
        correlation: Option<u64>,
        policy: TerminalToolsRequestPolicy,
        gesture_id: Option<u64>,
    ) -> Option<TerminalToolsRequest> {
        if kind == TerminalToolsRequestKind::SelectionAnchor {
            let previous_endpoint_key = RequestKey {
                source_id: owner.source_id,
                kind: TerminalToolsRequestKind::Selection,
            };
            if let Some(previous_endpoint) = self.active.remove(&previous_endpoint_key) {
                cancel_active_request(&previous_endpoint);
            }
        }

        let key = RequestKey {
            source_id: owner.source_id,
            kind,
        };
        if let Some(current) = self.active.get(&key)
            && current.running
            && !current.cancellable
        {
            return None;
        }
        if let Some(previous) = self.active.remove(&key) {
            cancel_active_request(&previous);
        }

        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        let cancellable = policy == TerminalToolsRequestPolicy::ReplaceCancellable;
        let selection_ack = matches!(
            kind,
            TerminalToolsRequestKind::Selection | TerminalToolsRequestKind::SelectionAnchor
        )
        .then(SelectionAcknowledgement::new);
        self.active.insert(
            key,
            ActiveRequest {
                owner: owner.clone(),
                generation,
                correlation,
                gesture_id,
                cancellable,
                running: true,
                cancellation: cancellable.then(CancellationToken::new),
                search_commit_gate: (kind == TerminalToolsRequestKind::Search)
                    .then(UiTerminalSearchCommitGate::new),
                selection_ack,
                _task: None,
            },
        );
        Some(TerminalToolsRequest {
            owner,
            kind,
            generation,
        })
    }

    /// Save the task handle to support collaboration during replacement or closure; tasks associated with invalid tickets will be immediately discarded.
    pub(super) fn install_task(&mut self, request: &TerminalToolsRequest, task: Task<()>) {
        let Some(active) = self.active.get_mut(&request.key()) else {
            return;
        };
        if active.generation != request.generation || active.owner != request.owner {
            return;
        }
        active._task = Some(task);
    }

    /// Mark the task as completed, but temporarily save the completed handle, to avoid destroying the current GPUI task within its own callback stack.
    pub(super) fn finish(&mut self, request: &TerminalToolsRequest) {
        if let Some(active) = self.current_mut(request) {
            active.running = false;
        }
    }

    /// Only after an application has accepted the selected view binding will an ACK be sent. Keyboard selections also need to trigger a request for replication.
    ///
    /// @author kongweiguang
    pub(super) fn finish_selection(&mut self, request: &TerminalToolsRequest, accepted: bool) {
        if let Some(active) = self.current_mut(request) {
            if let Some(ack) = &active.selection_ack {
                ack.finish(accepted);
            }
            active.running = false;
        }
    }

    /// Returns the ACK status of the most recently selected item. If there are no historical write operations, the system can directly read the currently confirmed selections.
    fn selection_ack(&self, owner: &TerminalToolsOwner) -> Option<SelectionAcknowledgement> {
        [
            TerminalToolsRequestKind::Selection,
            TerminalToolsRequestKind::SelectionAnchor,
        ]
        .into_iter()
        .filter_map(|kind| {
            self.active.get(&RequestKey {
                source_id: owner.source_id,
                kind,
            })
        })
        .filter(|active| active.owner == *owner)
        .max_by_key(|active| active.generation)
        .and_then(|active| active.selection_ack.as_ref())
        .cloned()
    }

    /// The Move/End function can only be used after waiting for the MouseDown event associated with the same gesture. Do not misuse this function as an anchor point for subsequent drags.
    fn selection_anchor_ack(
        &self,
        owner: &TerminalToolsOwner,
        gesture_id: u64,
    ) -> Option<SelectionAcknowledgement> {
        self.active
            .get(&RequestKey {
                source_id: owner.source_id,
                kind: TerminalToolsRequestKind::SelectionAnchor,
            })
            .filter(|active| active.owner == *owner && active.gesture_id == Some(gesture_id))
            .and_then(|active| active.selection_ack.as_ref())
            .cloned()
    }

    /// The snapshot may not have been refreshed after MouseUp occurs. Any final selections that haven’t been acknowledged should still be passed on to the next user who attempts to copy the file using Ctrl+C.
    pub(super) fn has_pending_selection(&self, owner: &TerminalToolsOwner) -> bool {
        [
            TerminalToolsRequestKind::Selection,
            TerminalToolsRequestKind::SelectionAnchor,
        ]
        .into_iter()
        .any(|kind| {
            self.active
                .get(&RequestKey {
                    source_id: owner.source_id,
                    kind,
                })
                .is_some_and(|active| {
                    active.owner == *owner
                        && active.running
                        && active
                            .selection_ack
                            .as_ref()
                            .is_some_and(|ack| ack.result().is_none())
                })
        })
    }

    /// Ultimately, it is chosen to continue using the confirmed text state between the ACK and the new snapshot. This prevents the accidental interpretation of the just-done drag selection as an interruption due to pressing Ctrl+C.
    pub(super) fn selection_may_be_present(&self, owner: &TerminalToolsOwner) -> bool {
        self.confirmed_selection_present.contains_key(owner) || self.has_pending_selection(owner)
    }

    /// The marker is updated only after the service confirms the new gesture or final text. Failed
    /// requests should not erase the old valid choices. Each confirmation advances the water level,
    /// allowing the in-transit snapshot to only revert to the old confirmation it saw when it was
    /// initiated.
    pub(super) fn set_confirmed_selection_present(
        &mut self,
        owner: &TerminalToolsOwner,
        present: bool,
    ) {
        if present {
            self.next_selection_confirmation =
                self.next_selection_confirmation.wrapping_add(1).max(1);
            self.confirmed_selection_present
                .insert(owner.clone(), self.next_selection_confirmation);
        } else {
            self.confirmed_selection_present.remove(owner);
        }
    }

    /// When the snapshot request is initiated, the confirmation level of the owner is frozen. If no marker is set, it will not be involved in subsequent revocations.
    ///
    /// @author kongweiguang
    pub(super) fn confirmed_selection_watermark(&self, owner: &TerminalToolsOwner) -> Option<u64> {
        self.confirmed_selection_present.get(owner).copied()
    }

    /// Only when the water level has not risen since the request was initiated, is it possible to cancel the old confirmations for new frames without selecting any areas.
    ///
    /// Use the monotonic water level instead of the snapshot revision to determine: the selection
    /// update does not advance the output revision, and any updated revision cannot distinguish
    /// between the new ACKs that arrive after this point. Changes in the water level indicate that
    /// the updated selection has been accepted after the request starts. This frame cannot be
    /// overturned even without a selected option; subsequent snapshots triggered by the new ACK
    /// will converge again.
    ///
    /// @author kongweiguang
    pub(super) fn clear_confirmed_selection_if_unchanged(
        &mut self,
        owner: &TerminalToolsOwner,
        watermark: Option<u64>,
    ) -> bool {
        let Some(watermark) = watermark else {
            return false;
        };
        if self.confirmed_selection_present.get(owner).copied() != Some(watermark) {
            return false;
        }
        self.confirmed_selection_present.remove(owner);
        true
    }

    /// Determine whether the request is still from the same source/operation. This prevents old feedback messages from overwriting new status information.
    pub(super) fn is_current(&self, request: &TerminalToolsRequest) -> bool {
        self.current(request).is_some()
    }

    /// Allow canceling the backend’s extensive historical scanning process, rather than simply discarding the UI receipts of old results.
    pub(super) fn cancellation_token(
        &self,
        request: &TerminalToolsRequest,
    ) -> Option<CancellationToken> {
        self.current(request)?.cancellation.clone()
    }

    /// Returns the submission gate with the same lifecycle as the current search ticket. This allows for the cancellation of the positioning process before any closures or replacements occur.
    ///
    /// @author kongweiguang
    fn search_commit_gate(
        &self,
        request: &TerminalToolsRequest,
    ) -> Option<UiTerminalSearchCommitGate> {
        self.current(request)?.search_commit_gate.clone()
    }

    /// Differentiate between log reading and log status changes, to prevent old read receipts from overwriting newly completed start/stop operations.
    pub(super) fn is_running(
        &self,
        owner: &TerminalToolsOwner,
        kind: TerminalToolsRequestKind,
    ) -> bool {
        let key = RequestKey {
            source_id: owner.source_id,
            kind,
        };
        self.active
            .get(&key)
            .is_some_and(|active| active.owner == *owner && active.running)
    }

    /// Bind the search results to the search request that generated them, rather than only accepting late-coordinates based on SessionId.
    pub(super) fn is_search_current(&self, owner: &TerminalToolsOwner, request_id: u64) -> bool {
        let key = RequestKey {
            source_id: owner.source_id,
            kind: TerminalToolsRequestKind::Search,
        };
        self.active
            .get(&key)
            .is_some_and(|active| active.owner == *owner && active.correlation == Some(request_id))
    }

    /// Cancel a view operation; non-cancelable log writes will continue to wait for a clear acknowledgment.
    pub(super) fn cancel(&mut self, owner: &TerminalToolsOwner, kind: TerminalToolsRequestKind) {
        let key = RequestKey {
            source_id: owner.source_id,
            kind,
        };
        let cancellable = self
            .active
            .get(&key)
            .is_some_and(|active| active.owner == *owner && active.cancellable);
        if cancellable && let Some(active) = self.active.remove(&key) {
            cancel_active_request(&active);
        }
    }

    /// The gesture is canceled, only the anchors and endpoints associated with the specified gesture ID are removed. The currently confirmed range remains intact.
    fn cancel_selection_gesture(&mut self, owner: &TerminalToolsOwner, gesture_id: u64) {
        for kind in [
            TerminalToolsRequestKind::Selection,
            TerminalToolsRequestKind::SelectionAnchor,
        ] {
            let key = RequestKey {
                source_id: owner.source_id,
                kind,
            };
            let should_cancel = self.active.get(&key).is_some_and(|active| {
                active.owner == *owner
                    && active.gesture_id == Some(gesture_id)
                    && active.cancellable
            });
            if should_cancel && let Some(active) = self.active.remove(&key) {
                cancel_active_request(&active);
            }
        }
    }

    /// When the resource is closed, the reading tasks related to this SessionId will be canceled. However, the results of the log start/stop operations will still be retained by the owner of those tasks.
    pub(super) fn cancel_session(&mut self, session_id: &SessionId) {
        self.confirmed_selection_present
            .retain(|owner, _| &owner.session_id != session_id);
        self.active.retain(|_, active| {
            let keep = &active.owner.session_id != session_id || !active.cancellable;
            if !keep {
                cancel_active_request(active);
            }
            keep
        });
    }

    /// When the tool view of the Agent or Pane is re-bound, its previous read tasks are canceled.
    pub(super) fn cancel_source(&mut self, source_id: EntityId) {
        self.confirmed_selection_present
            .retain(|owner, _| owner.source_id != source_id);
        self.active.retain(|key, active| {
            let keep = key.source_id != source_id || !active.cancellable;
            if !keep {
                cancel_active_request(active);
            }
            keep
        });
    }

    fn current(&self, request: &TerminalToolsRequest) -> Option<&ActiveRequest> {
        self.active.get(&request.key()).filter(|active| {
            active.generation == request.generation && active.owner == request.owner
        })
    }

    fn current_mut(&mut self, request: &TerminalToolsRequest) -> Option<&mut ActiveRequest> {
        self.active.get_mut(&request.key()).filter(|active| {
            active.generation == request.generation && active.owner == request.owner
        })
    }
}

impl Drop for TerminalToolsRuntime {
    /// Root may bypass the source-based cleanup process and exit directly; before discarding a task, explicitly cancel the reading process and release the copies that are waiting for selection ACK.
    fn drop(&mut self) {
        for active in self.active.values() {
            cancel_active_request(active);
        }
    }
}

/// When the cancel request is issued, it also wakes up the Copies that depend on it. This prevents waiters from hanging or reading old choices after the source is closed.
///
/// @author kongweiguang
fn cancel_active_request(active: &ActiveRequest) {
    if let Some(commit_gate) = &active.search_commit_gate {
        commit_gate.cancel();
    }
    if let Some(cancellation) = &active.cancellation {
        cancellation.cancel();
    }
    if let Some(ack) = &active.selection_ack {
        ack.finish(false);
    }
}

impl TerminalToolsRequest {
    /// The request key does not contain the “generation” field. This ensures that new requests from the same source can replace the existing tasks.
    fn key(&self) -> RequestKey {
        RequestKey {
            source_id: self.owner.source_id,
            kind: self.kind,
        }
    }
}

#[derive(Clone, Copy)]
enum SearchIntent {
    Reveal {
        selected_match: Option<usize>,
        safe_top_rows: u16,
    },
    PreserveViewport {
        selected_match: Option<usize>,
    },
}

impl RootView {
    /// It only intends to refresh the view revisions of the session tools that are still held by the current owner and are visible in the search bar.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_open_terminal_search_for_view_revision(
        &mut self,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(binding) = self.terminal_view_bindings.get(session_id).cloned() else {
            return;
        };
        if self.terminal_snapshot_for_binding(&binding).is_none() {
            return;
        }

        let mut sources = Vec::new();
        if let Some(source) = self.workspace_tools.get(session_id) {
            sources.push(source.clone());
        }
        if self.agent_terminal_session_id.as_ref() == Some(session_id)
            && let Some(source) = self.agent_terminal_tools.as_ref()
        {
            sources.push(source.clone());
        }
        let mut seen = HashSet::new();
        for source in sources {
            if !seen.insert(source.entity_id()) {
                continue;
            }
            let Some(owner) = resolve_owner(self, &source, session_id, cx) else {
                continue;
            };
            if !owner_is_current(self, &owner, cx) {
                continue;
            }
            source.update(cx, |tools, cx| {
                tools.refresh_search_after_view_revision(session_id, cx);
            });
        }
    }

    /// Events are distributed based on the source tool entity; each asynchronous notification retains information about the session, pane/agent, and request generation. It does not accept any input from the canvas mouse.
    ///
    /// @author kongweiguang
    pub(super) fn handle_terminal_tools_event_from(
        &mut self,
        source: Entity<TerminalToolsView>,
        event: &TerminalToolsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TerminalToolsEvent::Search {
                session_id,
                request_id,
                request,
                navigate,
                safe_top_rows,
            } => {
                if !self.search_from_tools(
                    source.clone(),
                    session_id,
                    *request_id,
                    request.clone(),
                    if *navigate {
                        SearchIntent::Reveal {
                            selected_match: None,
                            safe_top_rows: *safe_top_rows,
                        }
                    } else {
                        SearchIntent::PreserveViewport {
                            selected_match: None,
                        }
                    },
                    cx,
                ) {
                    source.update(cx, |tools, cx| {
                        tools.set_search_busy(session_id, *request_id, false, cx);
                    });
                }
            }
            TerminalToolsEvent::SelectMatch {
                session_id,
                request_id,
                request,
                selected_match,
                safe_top_rows,
            } => {
                if !self.search_from_tools(
                    source.clone(),
                    session_id,
                    *request_id,
                    request.clone(),
                    SearchIntent::Reveal {
                        selected_match: Some(*selected_match),
                        safe_top_rows: *safe_top_rows,
                    },
                    cx,
                ) {
                    source.update(cx, |tools, cx| {
                        tools.set_search_busy(session_id, *request_id, false, cx);
                    });
                }
            }
            TerminalToolsEvent::RefreshSearch {
                session_id,
                request_id,
                request,
                selected_match,
            } => {
                if !self.search_from_tools(
                    source.clone(),
                    session_id,
                    *request_id,
                    request.clone(),
                    SearchIntent::PreserveViewport {
                        selected_match: *selected_match,
                    },
                    cx,
                ) {
                    source.update(cx, |tools, cx| {
                        tools.set_search_busy(session_id, *request_id, false, cx);
                    });
                }
            }
            TerminalToolsEvent::ToggleSearch { session_id } => {
                if let Some(owner) = resolve_owner(self, &source, session_id, cx)
                    && owner_is_current(self, &owner, cx)
                    && let Some(binding) = self.terminal_view_bindings.get(session_id).cloned()
                {
                    if source.read(cx).search_overlay().is_some() {
                        let _ = self.close_terminal_search_for_binding(&binding, window, cx);
                    } else {
                        let _ = self.open_terminal_search_for_binding(&binding, window, cx);
                    }
                }
            }
            TerminalToolsEvent::ClearSearch { session_id } => {
                if let Some(owner) = resolve_owner(self, &source, session_id, cx) {
                    self.terminal_tools_runtime
                        .cancel(&owner, TerminalToolsRequestKind::Search);
                    self.refresh_transient_terminal(cx);
                }
            }
            TerminalToolsEvent::CloseSearch {
                session_id,
                via_escape,
                restore_focus,
            } => {
                if let Some(owner) = resolve_owner(self, &source, session_id, cx) {
                    self.terminal_tools_runtime
                        .cancel(&owner, TerminalToolsRequestKind::Search);
                    self.refresh_transient_terminal(cx);
                    if *restore_focus
                        && let Some(binding) = self.terminal_view_bindings.get(session_id).cloned()
                        && self.restore_terminal_focus_after_search_close(&binding, window, cx)
                        && *via_escape
                        && self.pane_input_binding_is_focused(&binding, window, cx)
                    {
                        // First, update the focus identity to prevent the first occurrence of events from resetting the ownership of the recently pressed buttons.
                        self.observe_keybinding_focus(window, cx);
                        self.keybinding_runtime.remember_terminal_shortcut_key(
                            &gpui_kit::Keystroke {
                                key: "escape".into(),
                                key_char: None,
                                modifiers: gpui_kit::Modifiers::default(),
                            },
                        );
                    }
                }
            }
            TerminalToolsEvent::SetSelection {
                session_id,
                selection,
                gesture_id,
                started,
                finalized,
                expected_revision,
                viewport,
            } => {
                self.update_selection_from_tools(
                    source,
                    session_id,
                    TerminalSelectionUpdate {
                        selection: *selection,
                        gesture_id: *gesture_id,
                        started: *started,
                        finalized: *finalized,
                        expected_revision: *expected_revision,
                        viewport: viewport.clone(),
                    },
                    cx,
                );
            }
            TerminalToolsEvent::CancelSelectionGesture {
                session_id,
                gesture_id,
            } => {
                if let Some(owner) = resolve_owner(self, &source, session_id, cx) {
                    self.terminal_tools_runtime
                        .cancel_selection_gesture(&owner, *gesture_id);
                }
            }
            TerminalToolsEvent::ClearSelection { session_id } => self.update_selection_from_tools(
                source,
                session_id,
                TerminalSelectionUpdate {
                    selection: None,
                    gesture_id: None,
                    started: false,
                    finalized: true,
                    expected_revision: None,
                    viewport: None,
                },
                cx,
            ),
            TerminalToolsEvent::CopySelection { session_id } => {
                self.copy_selection_from_tools(source, session_id, cx);
            }
            TerminalToolsEvent::OpenLink { link } => {
                if source_is_current(self, &source, cx) {
                    cx.open_url(link.as_str());
                }
            }
            TerminalToolsEvent::BroadcastStart { .. }
            | TerminalToolsEvent::BroadcastStop
            | TerminalToolsEvent::BroadcastCancel
            | TerminalToolsEvent::LogStart { .. }
            | TerminalToolsEvent::LogStop { .. }
            | TerminalToolsEvent::LogRefresh { .. } => {
                super::terminal_tool_actions::handle_terminal_tools_event_from(
                    self, source, event, window, cx,
                );
            }
            // The command block subscription has already processed this variant before calling this dispatcher. Therefore, any delayed duplicate routes will be rejected here.
            TerminalToolsEvent::CommandBlockAction { .. } => {}
        }
    }

    /// Enter a ticket that allows for both preview and explicit positioning, with the ability to submit it through the designated gate. The coordinates will only be used during the matching process.
    ///
    /// @author kongweiguang
    fn search_from_tools(
        &mut self,
        source: Entity<TerminalToolsView>,
        session_id: &SessionId,
        request_id: u64,
        request: TerminalSearchRequest,
        intent: SearchIntent,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(owner) = resolve_owner(self, &source, session_id, cx) else {
            return false;
        };
        let Some(binding) = self.terminal_view_bindings.get(session_id).cloned() else {
            return false;
        };
        if binding.session_id != *session_id
            || self.terminal_snapshot_for_binding(&binding).is_none()
        {
            return false;
        }
        let Some(ticket) = self.terminal_tools_runtime.begin(
            owner,
            TerminalToolsRequestKind::Search,
            Some(request_id),
            TerminalToolsRequestPolicy::ReplaceCancellable,
        ) else {
            return false;
        };
        let Some(caller_cancellation) = self.terminal_tools_runtime.cancellation_token(&ticket)
        else {
            self.terminal_tools_runtime
                .cancel(&ticket.owner, TerminalToolsRequestKind::Search);
            return false;
        };
        let Some(commit_gate) = self.terminal_tools_runtime.search_commit_gate(&ticket) else {
            self.terminal_tools_runtime
                .cancel(&ticket.owner, TerminalToolsRequestKind::Search);
            return false;
        };
        let session_id = session_id.clone();
        let service = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        source.update(cx, |tools, cx| {
            tools.set_search_busy(&session_id, request_id, true, cx);
        });

        let callback_ticket = ticket.clone();
        let callback_owner = ticket.owner.clone();
        let callback_binding = binding.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(caller_cancellation, move |cancellation| async move {
                    let (selected_match, viewport) = match intent {
                        SearchIntent::Reveal {
                            selected_match,
                            safe_top_rows,
                        } => (
                            selected_match,
                            UiTerminalSearchViewport::Reveal { safe_top_rows },
                        ),
                        SearchIntent::PreserveViewport { selected_match } => {
                            (selected_match, UiTerminalSearchViewport::PreserveViewport)
                        }
                    };
                    service
                        .search_ui_cancellable(
                            binding,
                            UiTerminalSearchRequest {
                                request,
                                selected_match,
                                viewport,
                                commit_gate,
                            },
                            cancellation,
                        )
                        .await
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root.terminal_tools_runtime.is_current(&callback_ticket)
                    || !root
                        .terminal_tools_runtime
                        .is_search_current(&callback_owner, request_id)
                {
                    return;
                }
                root.terminal_tools_runtime.finish(&callback_ticket);
                if !owner_is_current(root, &callback_owner, cx)
                    || root.terminal_view_bindings.get(&session_id) != Some(&callback_binding)
                {
                    source.update(cx, |tools, cx| {
                        tools.set_search_busy(&session_id, request_id, false, cx);
                    });
                    return;
                }
                source.update(cx, |tools, cx| {
                    tools.set_search_busy(&session_id, request_id, false, cx);
                    match result {
                        Ok(result) => {
                            tools.set_search_result(
                                &session_id,
                                request_id,
                                result.result,
                                result.revision,
                                result.reveal_safe_margin_reached,
                                cx,
                            );
                        }
                        Err(error) => tools.set_search_error(
                            &session_id,
                            request_id,
                            error.public_message(),
                            cx,
                        ),
                    }
                });
                root.refresh_transient_terminal(cx);
                root.request_visible_snapshot_for_session(&session_id, cx);
            });
        });
        self.terminal_tools_runtime.install_task(&ticket, task);
        true
    }

    /// Selected events include both the gesture phase and grid-related evidence. The viewport is given priority; only old events will be reverted to the previous revision state.
    ///
    /// @author kongweiguang
    fn update_selection_from_tools(
        &mut self,
        source: Entity<TerminalToolsView>,
        session_id: &SessionId,
        update: TerminalSelectionUpdate,
        cx: &mut Context<Self>,
    ) {
        let TerminalSelectionUpdate {
            selection,
            gesture_id,
            started,
            finalized,
            expected_revision,
            viewport,
        } = update;
        let Some(owner) = resolve_owner(self, &source, session_id, cx) else {
            return;
        };
        let Some(binding) = self.terminal_view_bindings.get(session_id).cloned() else {
            return;
        };
        if binding.session_id != *session_id
            || self.terminal_snapshot_for_binding(&binding).is_none()
        {
            return;
        }
        if started
            && (expected_revision.is_none() && viewport.is_none()
                || !selection.is_some_and(|selection| selection.start == selection.end))
        {
            return;
        }
        // The “revision” mechanism only protects the new anchor point associated with the MouseDown event. For gestures that have already been recognized, the Move/End anchor points remain unchanged.
        let expected_revision = (started && viewport.is_none())
            .then_some(expected_revision)
            .flatten();
        let anchor_ack = match (started, gesture_id) {
            (true, Some(_)) => None,
            (false, Some(gesture_id)) => {
                let Some(ack) = self
                    .terminal_tools_runtime
                    .selection_anchor_ack(&owner, gesture_id)
                else {
                    return;
                };
                Some(ack)
            }
            (false, None) => None,
            (true, None) => return,
        };
        self.terminal_tools_runtime
            .cancel(&owner, TerminalToolsRequestKind::Copy);
        if started || gesture_id.is_none() {
            self.terminal_tools_runtime
                .cancel(&owner, TerminalToolsRequestKind::Selection);
        }
        if gesture_id.is_none() {
            self.terminal_tools_runtime
                .cancel(&owner, TerminalToolsRequestKind::SelectionAnchor);
        }
        let kind = if started {
            TerminalToolsRequestKind::SelectionAnchor
        } else {
            TerminalToolsRequestKind::Selection
        };
        let Some(ticket) = self.terminal_tools_runtime.begin_with_gesture_id(
            owner.clone(),
            kind,
            None,
            TerminalToolsRequestPolicy::ReplaceCancellable,
            gesture_id,
        ) else {
            return;
        };
        let copy_on_selection = finalized
            && selection.is_some()
            && super::preferences::interaction_policy(self)
                .is_some_and(|policy| policy.copy_on_selection());
        let started_selection_kind = selection.map(|selection| selection.kind);
        let sessions = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let session_id = session_id.clone();
        let callback_binding = binding.clone();
        let selection_binding = binding.clone();
        let callback_ticket = ticket.clone();
        let callback_owner = owner.clone();
        let Some(caller_cancellation) = self.terminal_tools_runtime.cancellation_token(&ticket)
        else {
            self.terminal_tools_runtime
                .cancel(&owner, TerminalToolsRequestKind::Selection);
            return;
        };
        let task = cx.spawn(async move |this, cx| {
            let result = executor
                .run_cancellable(caller_cancellation, move |cancellation| async move {
                    if let Some(anchor_ack) = anchor_ack {
                        wait_for_selection_ack(anchor_ack, cancellation.clone()).await?;
                    }
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled("终端选择更新已取消"));
                    }
                    if let Some(viewport) = viewport {
                        sessions
                            .set_ui_selection_cancellable_in_viewport(
                                binding,
                                selection,
                                gesture_id,
                                viewport,
                                cancellation.clone(),
                            )
                            .await?;
                    } else {
                        sessions
                            .set_ui_selection_cancellable_with_revision(
                                binding,
                                selection,
                                gesture_id,
                                expected_revision,
                                cancellation.clone(),
                            )
                            .await?;
                    }
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled("终端选择更新已取消"));
                    }
                    if finalized {
                        sessions.selected_text_ui(selection_binding).await
                    } else {
                        Ok(None)
                    }
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root.terminal_tools_runtime.is_current(&callback_ticket) {
                    return;
                }
                let accepted = result.is_ok()
                    && owner_is_current(root, &callback_owner, cx)
                    && root.terminal_view_bindings.get(&session_id) == Some(&callback_binding);
                root.terminal_tools_runtime
                    .finish_selection(&callback_ticket, accepted);
                if !accepted {
                    if let Err(error) = &result
                        && error.public_code()
                            != kerminal_application::PublicErrorCode::Cancelled
                    {
                        let (generation_race, needs_binding_reconcile) =
                            match (&callback_owner.scope, &callback_binding.owner) {
                                (
                                    TerminalToolsOwnerScope::Workspace { pane_id, .. },
                                    SessionOwner::Ui { .. },
                                ) if root
                                    .workspace_runtime
                                    .session_for_pane(pane_id)
                                    == Some(&session_id) =>
                                {
                                    let reconnect_in_flight = root
                                        .session_action_projection(pane_id)
                                        .is_some_and(|action| action.busy);
                                    let current_binding =
                                        root.terminal_view_bindings.get(&session_id);
                                    let race = selection_conflict_is_generation_race(
                                        error.public_code(),
                                        &callback_binding,
                                        current_binding,
                                        reconnect_in_flight,
                                    );
                                    (
                                        race,
                                        race && !reconnect_in_flight
                                            && current_binding != Some(&callback_binding),
                                    )
                                }
                                _ => (false, false),
                            };
                        if !generation_race {
                            root.status = Some(error.public_message().into());
                        }
                        if let Some(gesture_id) = gesture_id {
                            root.terminal_tools_runtime
                                .cancel_selection_gesture(&callback_owner, gesture_id);
                            source.update(cx, |tools, cx| {
                                tools.cancel_canvas_selection_gesture_if(gesture_id, cx);
                            });
                        } else {
                            root.terminal_tools_runtime
                                .cancel(&callback_owner, TerminalToolsRequestKind::Selection);
                        }
                        if needs_binding_reconcile
                            && let SessionOwner::Ui { tab_id, pane_id } = &callback_binding.owner
                            && let TerminalToolsOwnerScope::Workspace {
                                pane_id: owner_pane_id,
                                ..
                            } = &callback_owner.scope
                            && owner_pane_id == pane_id
                        {
                            root.request_snapshot_binding_reconcile(
                                tab_id.clone(),
                                pane_id.clone(),
                                session_id.clone(),
                                cx,
                            );
                        }
                        if gesture_id.is_some()
                            && matches!(
                                &result,
                                Err(error)
                                    if error.public_code()
                                        == kerminal_application::PublicErrorCode::Conflict
                            )
                        {
                            root.request_visible_snapshot_for_session(&session_id, cx);
                        }
                        cx.notify();
                    }
                    return;
                }
                match result {
                    Ok(text) => {
                        if started {
                            // The accepted anchor clears an old character/block range; word/line starts immediately select content.
                            root.terminal_tools_runtime
                                .set_confirmed_selection_present(
                                    &callback_owner,
                                    started_selection_kind.is_some_and(|kind| {
                                        matches!(
                                            kind,
                                            kerminal_terminal::snapshot::TerminalSelectionKind::Word
                                                | kerminal_terminal::snapshot::TerminalSelectionKind::Line
                                        )
                                    }),
                                );
                        } else if finalized {
                            root.terminal_tools_runtime
                                .set_confirmed_selection_present(
                                    &callback_owner,
                                    text.as_ref().is_some_and(|text| !text.is_empty()),
                                );
                        }
                        if finalized {
                            let selected_chars = text
                                .as_ref()
                                .filter(|text| !text.is_empty())
                                .map(|text| text.chars().count());
                            if copy_on_selection
                                && let Some(text) = text
                                && !text.is_empty()
                                && !write_selection_clipboard(cx, text)
                            {
                                root.status = Some(crate::locale::text(
                                    "剪贴板未确认复制结果，选择已保留，可重试复制。",
                                    "Clipboard copy was not confirmed; the selection is kept so you can retry.",
                                ));
                            }
                            source.update(cx, |tools, cx| {
                                tools.set_selection_summary(&session_id, selected_chars, cx);
                            });
                        }
                        root.request_visible_snapshot_for_session(&session_id, cx);
                    }
                    Err(error) => root.status = Some(error.public_message().into()),
                }
                cx.notify();
            });
        });
        self.terminal_tools_runtime.install_task(&ticket, task);
    }

    /// Read the selected text from the original UI binding. Non-pane tool targets remain compatible through the old session-ID adapter.
    ///
    /// @author kongweiguang
    fn copy_selection_from_tools(
        &mut self,
        source: Entity<TerminalToolsView>,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(owner) = resolve_owner(self, &source, session_id, cx) else {
            return;
        };
        let Some(ticket) = self.terminal_tools_runtime.begin(
            owner,
            TerminalToolsRequestKind::Copy,
            None,
            TerminalToolsRequestPolicy::ReplaceCancellable,
        ) else {
            return;
        };
        let Some(caller_cancellation) = self.terminal_tools_runtime.cancellation_token(&ticket)
        else {
            self.terminal_tools_runtime
                .cancel(&ticket.owner, TerminalToolsRequestKind::Copy);
            return;
        };
        let selection_ack = self.terminal_tools_runtime.selection_ack(&ticket.owner);
        let service = self.services.sessions.clone();
        let executor = self.services.executor.clone();
        let view_binding = self.terminal_view_bindings.get(session_id).cloned();
        let session_id = session_id.clone();
        let callback_ticket = ticket.clone();
        let callback_owner = ticket.owner.clone();
        let task = cx.spawn(async move |this, cx| {
            let read_session_id = session_id.clone();
            let read_binding = view_binding;
            let result = executor
                .run_cancellable(caller_cancellation, move |cancellation| async move {
                    if let Some(selection_ack) = selection_ack {
                        wait_for_selection_ack(selection_ack, cancellation.clone()).await?;
                    }
                    if cancellation.is_cancelled() {
                        return Err(AppError::cancelled("复制终端选择已取消"));
                    }
                    let result = if let Some(binding) = read_binding {
                        service.selected_text_ui(binding).await
                    } else {
                        service.selected_text(read_session_id).await
                    };
                    if cancellation.is_cancelled() {
                        Err(AppError::cancelled("复制终端选择已取消"))
                    } else {
                        result
                    }
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root.terminal_tools_runtime.is_current(&callback_ticket) {
                    return;
                }
                root.terminal_tools_runtime.finish(&callback_ticket);
                if !owner_is_current(root, &callback_owner, cx) {
                    return;
                }
                match result {
                    Ok(Some(text)) if !text.is_empty() => {
                        root.status = if write_selection_clipboard(cx, text) {
                            None
                        } else {
                            Some(crate::locale::text(
                                "剪贴板未确认复制结果，选择已保留，可重试复制。",
                                "Clipboard copy was not confirmed; the selection is kept so you can retry.",
                            ))
                        };
                    }
                    Ok(Some(_) | None) => {
                        root.status = Some(crate::locale::text(
                            "当前没有可复制的终端选择",
                            "There is no terminal selection to copy.",
                        ));
                    }
                    Err(error) => {
                        root.status = Some(if error.public_code()
                            == kerminal_application::PublicErrorCode::Cancelled
                        {
                            crate::locale::text(
                                "终端选择尚未确认，未复制；请确认选择后重试。",
                                "The terminal selection was not confirmed; nothing was copied. Confirm it and retry.",
                            )
                        } else {
                            error.public_message().into()
                        })
                    }
                }
                cx.notify();
            });
        });
        self.terminal_tools_runtime.install_task(&ticket, task);
    }

    /// Search for, select, and take a new snapshot of the pane that is still visible only after copying it using the keyboard. Hide the Agent so that it does not occupy the central workspace.
    ///
    /// @author kongweiguang
    pub(super) fn request_visible_snapshot_for_session(
        &mut self,
        session_id: &SessionId,
        cx: &mut Context<Self>,
    ) {
        if let Some(pane_id) = self.workspace_runtime.pane_for_session(session_id) {
            let Some(pane) = self.workspace_runtime.pane(pane_id) else {
                return;
            };
            let tab_id = pane.tab_id.clone();
            let pane_id = pane_id.clone();
            self.request_workspace_pane_snapshot(tab_id, pane_id, cx);
        } else if (self.focused_agent_terminal || self.agent_terminal_visible)
            && self.agent_terminal_session_id.as_ref() == Some(session_id)
        {
            self.request_agent_snapshot(cx);
        }
    }

    /// Combining snapshot, the currently dragged selection, and service ACK allows for quick access options and right-click menus to remain available during the snapshot replay process.
    pub(crate) fn terminal_selection_may_be_present(
        &self,
        binding: &super::UiSessionBinding,
        source: &Entity<TerminalToolsView>,
        cx: &App,
    ) -> bool {
        if self.terminal_view_bindings.get(&binding.session_id) != Some(binding)
            || self.terminal_snapshot_for_binding(binding).is_none()
        {
            return false;
        }
        if source.read(cx).has_active_selection_gesture(binding) {
            return true;
        }
        resolve_owner(self, source, &binding.session_id, cx)
            .is_some_and(|owner| self.terminal_tools_runtime.selection_may_be_present(&owner))
            || self
                .terminal_snapshot_for_binding(binding)
                .is_some_and(|snapshot| snapshot.selection.is_some())
    }
}

/// It is necessary to distinguish between reconnects and real conflicts within different generations: When the old binding is removed or replaced with a new binding for the same session, users should not be prompted to drag again.
///
/// The caller still needs to ensure that the pane/session still belongs to the current workspace.
/// The `Conflict` of the same generation and with unchanged bindings must be retained to avoid
/// silently ignoring actual concurrent failures.
///
/// @author kongweiguang
fn selection_conflict_is_generation_race(
    error_code: PublicErrorCode,
    callback_binding: &UiSessionBinding,
    current_binding: Option<&UiSessionBinding>,
    reconnect_in_flight: bool,
) -> bool {
    if error_code != PublicErrorCode::Conflict {
        return false;
    }
    reconnect_in_flight
        || current_binding.is_none_or(|current| {
            current.session_id == callback_binding.session_id
                && current.owner == callback_binding.owner
                && current.session_generation != callback_binding.session_generation
        })
}

/// The “Copy” operation must wait until the last selected data is accepted by the service. If the cancel or invalidation occurs, reading the old selection will be rejected.
async fn wait_for_selection_ack(
    acknowledgement: SelectionAcknowledgement,
    cancellation: CancellationToken,
) -> Result<(), AppError> {
    acknowledgement.wait(cancellation).await
}

/// The GPUI write interface does not return any platform errors, so a read-back should be performed immediately to confirm the result. If there is a failure, the caller can retain the selected data for retrying.
fn write_selection_clipboard(cx: &mut Context<RootView>, text: String) -> bool {
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.clone()));
    cx.read_from_clipboard()
        .and_then(|item| item.text())
        .is_some_and(|clipboard_text| clipboard_text == text)
}

/// Only operations initiated from the pane/Agent tools still owned by Root can be established. Global image notifications are not supported in this case.
pub(super) fn resolve_owner(
    root: &RootView,
    source: &Entity<TerminalToolsView>,
    session_id: &SessionId,
    cx: &App,
) -> Option<TerminalToolsOwner> {
    if source.read(cx).session_id() != Some(session_id) {
        return None;
    }
    let source_id = source.entity_id();
    if root.agent_terminal_session_id.as_ref() == Some(session_id)
        && root
            .agent_terminal_tools
            .as_ref()
            .is_some_and(|tools| tools.entity_id() == source_id)
    {
        return Some(TerminalToolsOwner {
            source_id,
            session_id: session_id.clone(),
            scope: TerminalToolsOwnerScope::Agent {
                generation: root.agent_watch_generation,
            },
        });
    }

    if root
        .workspace_tools
        .get(session_id)
        .is_some_and(|tools| tools.entity_id() == source_id)
    {
        let pane_id = root.workspace_runtime.pane_for_session(session_id)?.clone();
        if root.workspace_runtime.session_for_pane(&pane_id) != Some(session_id) {
            return None;
        }
        let generation = root
            .workspace_restore_generations
            .get(&pane_id)
            .copied()
            .unwrap_or_default();
        return Some(TerminalToolsOwner {
            source_id,
            session_id: session_id.clone(),
            scope: TerminalToolsOwnerScope::Workspace {
                pane_id,
                generation,
            },
        });
    }
    None
}

/// Rejection of re-investment occurs immediately upon any changes in resource ownership or generation status. No re-investment is performed for the current activity tab.
pub(super) fn owner_is_current(root: &RootView, owner: &TerminalToolsOwner, cx: &App) -> bool {
    match &owner.scope {
        TerminalToolsOwnerScope::Agent { generation } => {
            root.agent_watch_generation == *generation
                && root.agent_terminal_session_id.as_ref() == Some(&owner.session_id)
                && root
                    .agent_terminal_tools
                    .as_ref()
                    .is_some_and(|tools| tools.entity_id() == owner.source_id)
                && root
                    .agent_terminal_tools
                    .as_ref()
                    .is_some_and(|tools| tools.read(cx).session_id() == Some(&owner.session_id))
        }
        TerminalToolsOwnerScope::Workspace {
            pane_id,
            generation,
        } => {
            root.workspace_restore_generations
                .get(pane_id)
                .copied()
                .unwrap_or_default()
                == *generation
                && root.workspace_runtime.session_for_pane(pane_id) == Some(&owner.session_id)
                && root
                    .workspace_tools
                    .get(&owner.session_id)
                    .is_some_and(|tools| tools.entity_id() == owner.source_id)
                && root
                    .workspace_tools
                    .get(&owner.session_id)
                    .is_some_and(|tools| tools.read(cx).session_id() == Some(&owner.session_id))
        }
    }
}

/// Only the Root account, who is currently registered as a pane/Agent, can perform linking or broadcast actions without maintaining a session.
pub(super) fn source_is_current(
    root: &RootView,
    source: &Entity<TerminalToolsView>,
    cx: &App,
) -> bool {
    source
        .read(cx)
        .session_id()
        .and_then(|session_id| resolve_owner(root, source, session_id, cx))
        .is_some_and(|owner| owner_is_current(root, &owner, cx))
}

/// The snapshot reads the confirmation level of the same owner when it starts; panes without tool views do not participate in marking coordination.
///
/// The water level must be reached before spawning. Any ACK received after that will simply raise the water level, making it impossible to undo the updates made during this process.
///
/// @author kongweiguang
pub(super) fn selection_reconcile_target(
    root: &RootView,
    source: Option<&Entity<TerminalToolsView>>,
    session_id: &SessionId,
    cx: &App,
) -> Option<(TerminalToolsOwner, Option<u64>)> {
    let source = source?;
    let owner = resolve_owner(root, source, session_id, cx)?;
    let watermark = root
        .terminal_tools_runtime
        .confirmed_selection_watermark(&owner);
    Some((owner, watermark))
}

/// For newly received frames from the same owner, if no selection is indicated, the old acknowledgments will be revoked. Whether the water level advances or the owner/binding relationship becomes invalid, the new ACKs will still be retained.
///
/// When the editor clears the selection during operations like “alternative screen”, “erase”, or
/// “reflow”, only this path can convert the “copyable” status to “no selection”. Otherwise,
/// Ctrl+C/Esc will permanently affect the current selection. It’s not possible to trigger Ctrl+C
/// here: The keyboard input will be processed as a normal interrupt after the selection is revoked.
/// If asynchronous copying fails, there’s no way to secretly reissue the interrupt command.
///
/// @author kongweiguang
pub(super) fn reconcile_confirmed_selection_after_snapshot(
    root: &mut RootView,
    target: Option<&(TerminalToolsOwner, Option<u64>)>,
    binding_is_current: bool,
    snapshot_has_selection: bool,
    cx: &mut Context<RootView>,
) {
    if snapshot_has_selection || !binding_is_current {
        return;
    }
    let Some((owner, watermark)) = target else {
        return;
    };
    if !owner_is_current(root, owner, cx)
        || !root
            .terminal_tools_runtime
            .clear_confirmed_selection_if_unchanged(owner, *watermark)
    {
        return;
    }
    // The summary and keyboard interactions use the same invalid evidence, thereby preventing the tool panel from continuing to display incorrect character counts or the copy button.
    let source = match &owner.scope {
        TerminalToolsOwnerScope::Workspace { .. } => root.workspace_tools.get(&owner.session_id),
        TerminalToolsOwnerScope::Agent { .. } => root.agent_terminal_tools.as_ref(),
    };
    if let Some(source) = source {
        source.update(cx, |tools, cx| {
            tools.set_selection_summary(&owner.session_id, None, cx);
        });
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_terminal_tools_runtime.rs"]
mod tests;

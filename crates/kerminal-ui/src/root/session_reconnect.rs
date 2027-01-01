//! Explicit reconnection control for the front-end terminal pane; no new sessions are created, and existing targets are not replaced.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui_kit::{AppContext as _, Context, Window};
use kerminal_application::{
    AppError, PublicErrorCode, SessionService,
    sessions::{SessionFilter, SessionReconnectStatus, UiSessionBinding},
};
use kerminal_domain::{
    identity::{PaneId, SessionId, TabId},
    sessions::{SessionInfo, SessionLifecycle, SessionOwner, SessionTarget},
};
use tokio_util::sync::CancellationToken;

use super::{RootView, workspace_runtime::RuntimePanePhase};

/// The title bar uniquely defines the session actions; both re-establishing the transport during operation and restoring connections after disconnection are represented in the same slot.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SessionActionProjection {
    pub binding: UiSessionBinding,
    pub busy: bool,
    /// The ongoing attempts are used to cancel the same button in the title bar; there are no cancelable targets in the stable state.
    pub attempt_id: Option<u64>,
    /// The canceled request has been submitted, but the receipt has not been cleared yet. The button must remain disabled, and no new requests can be submitted instead.
    pub cancelling: bool,
    /// Reconnecting is ongoing in the background (including the stages of avoidance and connection establishment); users can cancel by clicking the button on the title bar.
    pub auto_reconnecting: bool,
    /// Current attempt number for automatic reconnection (starting from 1; 0 indicates no attempt has been made).
    pub attempt: u8,
    /// The maximum number of attempts allowed for automatic reconnection in this round.
    pub max_attempts: u8,
    /// The reason for the deactivation due to the most recent disconnection or reconnection failure, used for hover description.
    pub last_error: Option<String>,
}

impl SessionActionProjection {
    /// Automatic connection cannot cancel any local tickets. When service notifications are missed, the lifecycle can be checked again.
    ///
    /// @author kongweiguang
    pub(super) fn is_automatic_connecting(&self) -> bool {
        self.busy && self.attempt_id.is_none()
    }
}

/// A service observation for the right rail reader; the target and generation are confirmed together with SessionService.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SessionPanelObservation {
    pub binding: UiSessionBinding,
    pub target: SessionTarget,
    pub lifecycle: SessionLifecycle,
}

/// The real list of the same SessionId, the state of automatic reconnection, and engine generation; these must be consistent in the same query round.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ReconnectObservation {
    info: SessionInfo,
    session_generation: u64,
    reconnect_status: SessionReconnectStatus,
}

/// Asynchronous refresh only applies to queries that are still active in the current pane incarnation at the time of initiation.
#[derive(Clone, Debug, Eq, PartialEq)]
struct RefreshTicket {
    incarnation: u64,
    revision: u64,
    session_id: SessionId,
    owner: SessionOwner,
    target: SessionTarget,
}

/// The cancel token for the executor is installed by the background task; the UI may cancel it before the installation is completed. Therefore, atomic markers are used to handle race conditions.
#[derive(Default)]
struct ReconnectCancellation {
    requested: AtomicBool,
    runtime_token: Mutex<Option<CancellationToken>>,
}

impl ReconnectCancellation {
    /// Cancel the installation of the executor token as a unique transport source, and merge any previously reached panes.
    fn install(&self, token: CancellationToken) {
        let mut slot = self
            .runtime_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(token.clone());
        if self.requested.load(Ordering::Acquire) {
            token.cancel();
        }
    }

    /// Only the cancellation of the collaboration is issued; the specific channel/PTY cleanup is still held by the SessionService in the future until ACK.
    fn cancel(&self) {
        self.requested.store(true, Ordering::Release);
        if let Some(token) = self
            .runtime_token
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            token.cancel();
        }
    }
}

/// The cache of a single pane serves only to support the renderer. The actual attempts carried out are stored separately in the executor until the executor receives an acknowledgment from the service.
struct PaneReconnectState {
    incarnation: u64,
    refresh_revision: u64,
    observation: Option<ReconnectObservation>,
    active_attempt: Option<u64>,
    auto_cancelling: bool,
    result: ReconnectResultState,
}

/// The display status of the most recently completed operations. Terminal-specific details such as input/output codes are not stored here.
#[derive(Clone, Debug, Eq, PartialEq)]
enum ReconnectResultState {
    Ready,
    Failed(String),
    Cancelled,
}

/// The executor task is still responsible for ongoing reconnection and cancellation processes; the UI only retains its projection-related information.
struct InFlightReconnect {
    pane_id: PaneId,
    tab_id: TabId,
    incarnation: u64,
    binding: UiSessionBinding,
    target: SessionTarget,
    cancellation: Arc<ReconnectCancellation>,
    cancelling: bool,
}

/// Differentiate between reconnections within the same lifecycle controller based on the type of operation, and explicit user-restarts.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionOperationKind {
    Reconnect,
    Restart,
}

/// Maintain the reconnect observation based on the stable PaneId. Old tasks that are replaced across panes cannot overwrite the status of the new pane.
#[derive(Default)]
pub(super) struct SessionReconnectController {
    next_identity: u64,
    panes: HashMap<PaneId, PaneReconnectState>,
    in_flight: HashMap<u64, InFlightReconnect>,
}

impl SessionReconnectController {
    /// Start a round of live session queries, and return the pane containing the results of rejected requests, along with its incarnation/revision number.
    fn begin_refresh(
        &mut self,
        pane_id: &PaneId,
        session_id: SessionId,
        owner: SessionOwner,
        target: SessionTarget,
    ) -> RefreshTicket {
        let incarnation = self.ensure_pane(pane_id).incarnation;
        let state = self.panes.get_mut(pane_id);
        match state {
            Some(state) => {
                state.refresh_revision = state.refresh_revision.wrapping_add(1).max(1);
                RefreshTicket {
                    incarnation,
                    revision: state.refresh_revision,
                    session_id,
                    owner,
                    target,
                }
            }
            None => RefreshTicket {
                incarnation,
                revision: 0,
                session_id,
                owner,
                target,
            },
        }
    }

    /// Only the latest queries from the current pane can replace the observations. Failed queries will have their expired reconnect buttons removed.
    fn finish_refresh(
        &mut self,
        pane_id: &PaneId,
        ticket: RefreshTicket,
        result: Result<ReconnectObservation, AppError>,
    ) {
        let Some(state) = self.panes.get_mut(pane_id) else {
            return;
        };
        if state.incarnation != ticket.incarnation || state.refresh_revision != ticket.revision {
            return;
        }
        match result {
            Ok(observation) => {
                if observation.info.session_id != ticket.session_id
                    || observation.info.owner != ticket.owner
                    || observation.info.target != ticket.target
                {
                    state.observation = None;
                    return;
                }
                let became_running = observation.info.lifecycle == SessionLifecycle::Running;
                let auto_active = observation.reconnect_status.active;
                state.observation = Some(observation);
                if became_running || !auto_active {
                    state.auto_cancelling = false;
                }
                if state.active_attempt.is_none() && became_running {
                    state.result = ReconnectResultState::Ready;
                }
            }
            Err(_) => state.observation = None,
        }
    }

    /// It involves registering a unique reconnection method that is identical to the cache binding mechanism. When the system is running, it performs a restart operation; after disconnection, it proceeds with a reconnection process.
    ///
    /// The admission lifecycle of the two types of service entrances is different, but they share
    /// the same pane lock and generation verification. Therefore, returning the actual operation
    /// type for background tasks to choose from does not expand the contract associated with normal
    /// MCP reconnection.
    ///
    /// @author kongweiguang
    fn begin_attempt(
        &mut self,
        pane_id: &PaneId,
        tab_id: &TabId,
        binding: UiSessionBinding,
        target: SessionTarget,
    ) -> Option<(u64, Arc<ReconnectCancellation>, SessionOperationKind)> {
        let observation = self.panes.get(pane_id)?.observation.as_ref()?;
        if observation.reconnect_status.active {
            return None;
        }
        let kind = match observation.info.lifecycle {
            SessionLifecycle::Running => SessionOperationKind::Restart,
            SessionLifecycle::Exited | SessionLifecycle::Failed => SessionOperationKind::Reconnect,
            _ => return None,
        };
        let (attempt_id, cancellation) =
            self.begin_operation(pane_id, tab_id, binding, target, kind)?;
        Some((attempt_id, cancellation, kind))
    }

    /// Both types of in-place service operations are grouped under the same panel, and the refresh notifications before the operations start are disabled.
    ///
    /// @author kongweiguang
    fn begin_operation(
        &mut self,
        pane_id: &PaneId,
        tab_id: &TabId,
        binding: UiSessionBinding,
        target: SessionTarget,
        kind: SessionOperationKind,
    ) -> Option<(u64, Arc<ReconnectCancellation>)> {
        if self
            .in_flight
            .values()
            .any(|attempt| attempt.pane_id == *pane_id)
        {
            return None;
        }
        let state = self.panes.get(pane_id)?;
        let observation = state.observation.as_ref()?;
        let operation_allowed = match kind {
            SessionOperationKind::Reconnect => can_reconnect(&observation.info),
            SessionOperationKind::Restart => can_restart(&observation.info),
        };
        if !observation_matches(observation, tab_id, pane_id, &binding, &target)
            || !operation_allowed
            || state.active_attempt.is_some()
        {
            return None;
        }
        let incarnation = state.incarnation;
        let attempt_id = self.next_identity();
        let cancellation = Arc::new(ReconnectCancellation::default());
        if let Some(state) = self.panes.get_mut(pane_id) {
            state.refresh_revision = state.refresh_revision.wrapping_add(1).max(1);
            state.active_attempt = Some(attempt_id);
            state.result = ReconnectResultState::Ready;
        }
        self.in_flight.insert(
            attempt_id,
            InFlightReconnect {
                pane_id: pane_id.clone(),
                tab_id: tab_id.clone(),
                incarnation,
                binding,
                target,
                cancellation: Arc::clone(&cancellation),
                cancelling: false,
            },
        );
        Some((attempt_id, cancellation))
    }

    /// Only attempts that match perfectly will be canceled. The status and owner will remain intact until the manager completes the cleanup of the transport and returns.
    fn cancel_attempt(
        &mut self,
        pane_id: &PaneId,
        binding: &UiSessionBinding,
        attempt_id: u64,
    ) -> bool {
        let Some(attempt) = self.in_flight.get_mut(&attempt_id) else {
            return false;
        };
        if attempt.pane_id != *pane_id || attempt.binding != *binding {
            return false;
        }
        attempt.cancelling = true;
        attempt.cancellation.cancel();
        if let Some(state) = self.panes.get_mut(pane_id)
            && state.incarnation == attempt.incarnation
            && state.active_attempt == Some(attempt_id)
        {
            state.refresh_revision = state.refresh_revision.wrapping_add(1).max(1);
        }
        true
    }

    /// When the pane is closed or replaced, it becomes invisible and the task is canceled. However, the in-flight owner remains available for service acknowledgment.
    pub(super) fn cancel_for_pane(&mut self, pane_id: &PaneId) {
        self.panes.remove(pane_id);
        for attempt in self
            .in_flight
            .values_mut()
            .filter(|attempt| attempt.pane_id == *pane_id)
        {
            attempt.cancelling = true;
            attempt.cancellation.cancel();
        }
    }

    /// The received Closed confirmation has been verified by the Root in the runtime panel. Old queries are no longer valid; only the original service’s credentials continue to be used for identification purposes.
    ///
    /// @author kongweiguang
    fn record_closed_observation(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        session_id: &SessionId,
        target: &SessionTarget,
    ) {
        let owner = SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
        let preserved = self
            .panes
            .get(pane_id)
            .and_then(|state| state.observation.as_ref())
            .filter(|observation| {
                observation.info.session_id == *session_id
                    && observation.info.owner == owner
                    && observation.info.target == *target
            })
            .cloned()
            .map(|mut observation| {
                observation.info.lifecycle = SessionLifecycle::Closed;
                observation
            });

        // First, remove the old version of the data. Then, restore the cache. Any late refresh/ACK operations will not be able to overwrite those with Closed status.
        self.cancel_for_pane(pane_id);
        if let Some(observation) = preserved {
            self.ensure_pane(pane_id).observation = Some(observation);
        }
    }

    /// The in-flight owner will only be released after the service operations are completed. The final state is returned for the Root to decide whether to proceed with the action or return to the previous state.
    ///
    /// The expiration of the incarnation prevents any changes to the current panel’s display state. Therefore, `None` is returned instead of a pseudo-success result.
    fn finish_attempt(
        &mut self,
        attempt_id: u64,
        result: Result<ReconnectObservation, AppError>,
    ) -> Option<ReconnectResultState> {
        let attempt = self.in_flight.remove(&attempt_id)?;
        let state = self.panes.get_mut(&attempt.pane_id)?;
        if state.incarnation != attempt.incarnation || state.active_attempt != Some(attempt_id) {
            return None;
        }
        state.active_attempt = None;
        match result {
            Ok(observation) => {
                if observation.info.session_id != attempt.binding.session_id
                    || observation.info.target != attempt.target
                    || observation.info.owner != attempt.binding.owner
                    || observation.info.lifecycle != SessionLifecycle::Running
                    || observation.session_generation <= attempt.binding.session_generation
                {
                    state.result = ReconnectResultState::Failed(
                        "重新连接完成后会话身份或代次未能确认。".to_owned(),
                    );
                } else {
                    state.observation = Some(observation);
                    state.result = ReconnectResultState::Ready;
                }
            }
            Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                state.result = ReconnectResultState::Cancelled;
            }
            Err(error) => {
                state.result = ReconnectResultState::Failed(error.public_message().to_owned());
            }
        }
        Some(state.result.clone())
    }

    /// Marking that the background reconnection is being canceled to prevent repeated cancellation or incorrect activation of buttons before the new status is confirmed.
    ///
    /// @author kongweiguang
    fn begin_auto_cancel(
        &mut self,
        pane_id: &PaneId,
        binding: &UiSessionBinding,
    ) -> Option<(u64, SessionId)> {
        let state = self.panes.get_mut(pane_id)?;
        let observation = state.observation.as_ref()?;
        if state.active_attempt.is_some()
            || state.auto_cancelling
            || !observation.reconnect_status.active
            || observation.info.session_id != binding.session_id
            || observation.info.owner != binding.owner
            || observation.session_generation != binding.session_generation
        {
            return None;
        }
        state.auto_cancelling = true;
        Some((state.incarnation, binding.session_id.clone()))
    }

    /// Cancel the automatic reconnection markers for panes of the same generation; outdated incarnations will not interfere with the newly replaced panes.
    ///
    /// @author kongweiguang
    fn finish_auto_cancel(&mut self, pane_id: &PaneId, incarnation: u64) {
        if let Some(state) = self.panes.get_mut(pane_id)
            && state.incarnation == incarnation
        {
            state.auto_cancelling = false;
        }
    }

    /// Retain the precise session identity and automatically maintain the connection state; manual operations during transit only expose the same attempt.
    ///
    /// @author kongweiguang
    fn action_projection(
        &self,
        pane_id: &PaneId,
        tab_id: &TabId,
        session_id: &SessionId,
        target: &SessionTarget,
        phase: RuntimePanePhase,
    ) -> Option<SessionActionProjection> {
        if phase != RuntimePanePhase::Ready {
            return None;
        }
        if let Some((attempt_id, attempt)) = self.in_flight.iter().find(|(_, attempt)| {
            attempt.pane_id == *pane_id
                && attempt.tab_id == *tab_id
                && attempt.binding.session_id == *session_id
                && attempt.target == *target
                && self
                    .panes
                    .get(pane_id)
                    .is_some_and(|state| attempt.incarnation == state.incarnation)
        }) {
            return Some(SessionActionProjection {
                binding: attempt.binding.clone(),
                busy: true,
                attempt_id: Some(*attempt_id),
                cancelling: attempt.cancelling,
                auto_reconnecting: false,
                attempt: 0,
                max_attempts: 0,
                last_error: None,
            });
        }
        if self
            .in_flight
            .values()
            .any(|attempt| attempt.pane_id == *pane_id)
        {
            return None;
        }

        let state = self.panes.get(pane_id)?;
        let observation = state.observation.as_ref()?;
        let binding = UiSessionBinding {
            session_id: observation.info.session_id.clone(),
            owner: observation.info.owner.clone(),
            session_generation: observation.session_generation,
        };
        if observation.info.session_id != *session_id
            || observation.info.target != *target
            || !observation_matches(observation, tab_id, pane_id, &binding, target)
            || (!can_restart(&observation.info)
                && observation.info.lifecycle != SessionLifecycle::Starting)
        {
            return None;
        }
        let auto_reconnecting = observation.reconnect_status.active;
        let busy = observation.info.lifecycle == SessionLifecycle::Starting || auto_reconnecting;
        Some(SessionActionProjection {
            binding,
            busy,
            attempt_id: None,
            cancelling: auto_reconnecting && state.auto_cancelling,
            auto_reconnecting,
            attempt: observation.reconnect_status.attempt,
            max_attempts: observation.reconnect_status.max_attempts,
            last_error: observation.reconnect_status.last_error.clone(),
        })
    }

    /// Only the services that are the most recent and fully match the panel’s identity will be exported. If reconnection does not result in any improvement, the old generations will not be shared with the panel.
    ///
    /// @author kongweiguang
    pub(super) fn panel_observation(
        &self,
        pane_id: &PaneId,
        tab_id: &TabId,
        session_id: &SessionId,
        target: &SessionTarget,
    ) -> Option<SessionPanelObservation> {
        let observation = self.panes.get(pane_id)?.observation.as_ref()?;
        let has_uncancelled_attempt = self
            .in_flight
            .values()
            .any(|attempt| attempt.pane_id == *pane_id && !attempt.cancelling);
        if has_uncancelled_attempt
            || (observation.info.lifecycle != SessionLifecycle::Closed
                && self
                    .in_flight
                    .values()
                    .any(|attempt| attempt.pane_id == *pane_id))
        {
            return None;
        }
        let binding = UiSessionBinding {
            session_id: observation.info.session_id.clone(),
            owner: observation.info.owner.clone(),
            session_generation: observation.session_generation,
        };
        if observation.info.session_id != *session_id
            || observation.info.target != *target
            || !observation_matches(observation, tab_id, pane_id, &binding, target)
        {
            return None;
        }
        Some(SessionPanelObservation {
            binding,
            target: observation.info.target.clone(),
            lifecycle: observation.info.lifecycle,
        })
    }

    /// Create or obtain a Pane incarnation; increment the replacement lifecycle for instances with the same PaneId.
    fn ensure_pane(&mut self, pane_id: &PaneId) -> &mut PaneReconnectState {
        if !self.panes.contains_key(pane_id) {
            let incarnation = self.next_identity();
            self.panes.insert(
                pane_id.clone(),
                PaneReconnectState {
                    incarnation,
                    refresh_revision: 0,
                    observation: None,
                    active_attempt: None,
                    auto_cancelling: false,
                    result: ReconnectResultState::Ready,
                },
            );
        }
        // The insertion of the branch is guaranteed to succeed. If there are any errors in the internal state of the HashMap, an alternative empty state will be returned instead of causing a panic.
        self.panes
            .entry(pane_id.clone())
            .or_insert_with(|| PaneReconnectState {
                incarnation: 0,
                refresh_revision: 0,
                observation: None,
                active_attempt: None,
                auto_cancelling: false,
                result: ReconnectResultState::Ready,
            })
    }

    /// Generates incremental IDs that are no longer used within the controller, thereby avoiding delays in ACK messages after the pane is replaced. This helps prevent conflicts with newly performed operations.
    fn next_identity(&mut self) -> u64 {
        self.next_identity = self.next_identity.wrapping_add(1).max(1);
        self.next_identity
    }
}

impl RootView {
    /// For native acceptance tests, only the results of reconnections need to be read-back. If a real failure occurs, it should be reported as soon as possible, rather than waiting until the read-back times out.
    #[cfg(feature = "right-rail-acceptance")]
    pub fn right_rail_acceptance_reconnect_error(
        &self,
        binding: &UiSessionBinding,
    ) -> Option<&str> {
        let SessionOwner::Ui { pane_id, .. } = &binding.owner else {
            return None;
        };
        match &self.session_reconnect.panes.get(pane_id)?.result {
            ReconnectResultState::Failed(message) => Some(message),
            _ => None,
        }
    }

    /// Query the actual sessions and generations of targets that can be reconnectioned; previous queries cannot overwrite the results of pane replacement.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_session_reconnect_state(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.workspace_runtime.pane(&pane_id) else {
            self.session_reconnect.cancel_for_pane(&pane_id);
            return;
        };
        let Some(session_id) = pane.session_id.clone() else {
            self.session_reconnect.cancel_for_pane(&pane_id);
            return;
        };
        let Some(target) = pane.target.clone() else {
            self.session_reconnect.cancel_for_pane(&pane_id);
            self.refresh_workspace_views(cx);
            return;
        };
        if pane.tab_id != tab_id || pane.phase != RuntimePanePhase::Ready {
            self.session_reconnect.cancel_for_pane(&pane_id);
            return;
        }
        let owner = SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
        let ticket = self.session_reconnect.begin_refresh(
            &pane_id,
            session_id.clone(),
            owner.clone(),
            target.clone(),
        );
        let sessions = Arc::clone(&self.services.sessions);
        let executor = self.services.executor.clone();
        let this = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            let result = executor
                .run(move |_| async move {
                    read_live_observation(sessions, session_id, owner, target).await
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if root.workspace_pane_matches(&tab_id, &pane_id, &ticket) {
                    root.session_reconnect
                        .finish_refresh(&pane_id, ticket, result);
                    root.refresh_workspace_views(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Provide a unique reconnect button for the terminal title bar; also provide a way to cancel the same attempt through projection.
    ///
    /// @author kongweiguang
    pub(super) fn session_action_projection(
        &self,
        pane_id: &PaneId,
    ) -> Option<SessionActionProjection> {
        let pane = self.workspace_runtime.pane(pane_id)?;
        self.session_reconnect.action_projection(
            pane_id,
            &pane.tab_id,
            pane.session_id.as_ref()?,
            pane.target.as_ref()?,
            pane.phase,
        )
    }

    /// The currently active sessions during startup are not yet writable. Keeping the unconnected
    /// markers prevents the title bar from jumping horizontally during repeated retries. These
    /// markers only come from the service observations of the current pane, and are removed
    /// immediately after the operation ends.
    ///
    /// @author kongweiguang
    pub(super) fn pane_session_disconnected(&self, pane_id: &PaneId) -> bool {
        self.session_reconnect
            .panes
            .get(pane_id)
            .and_then(|state| state.observation.as_ref())
            .is_some_and(|observation| {
                matches!(
                    observation.info.lifecycle,
                    SessionLifecycle::Starting
                        | SessionLifecycle::Exited
                        | SessionLifecycle::Failed
                )
            })
    }

    /// The pane and its owner are reconnected in place. The transport mechanism is rebuilt during operation, and the connection is restored after disconnection. This maintains the same semantics for users.
    ///
    /// Starting the process cancels any previous inputs and unfinished selections, preventing the
    /// old generation from continuing to be written to. Completed, failed, and canceled operations
    /// are read again with precise binding. The old directory and snapshot records become invalid,
    /// and the old directory cannot be inherited from persistent storage before the first frame of
    /// the new generation. The intention to return focus is retained until the next transition, and
    /// input is only restored when the user remains at the original focus and the new binding is
    /// writable.
    ///
    /// @author kongweiguang
    pub(super) fn reconnect_workspace_pane(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        binding: UiSessionBinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.workspace_runtime.pane(&pane_id) else {
            return;
        };
        let Some(target) = pane.target.clone() else {
            self.status = Some("此 pane 当前没有可重连的终端会话。".into());
            cx.notify();
            return;
        };
        let expected_owner = SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id: pane_id.clone(),
        };
        if pane.tab_id != tab_id
            || pane.phase != RuntimePanePhase::Ready
            || pane.session_id.as_ref() != Some(&binding.session_id)
            || binding.owner != expected_owner
        {
            self.status = Some("重连请求已过期，终端绑定需要刷新。".into());
            cx.notify();
            return;
        }
        let host_key_lease = pane.external_lease.clone();
        let Some((attempt_id, cancellation, operation)) = self.session_reconnect.begin_attempt(
            &pane_id,
            &tab_id,
            binding.clone(),
            target.clone(),
        ) else {
            self.status = Some("此终端当前不可重连，状态已变化或正在处理另一请求。".into());
            cx.notify();
            return;
        };
        self.refresh_proxy_panel(cx);
        let _ = self
            .workspace_runtime
            .invalidate_session_snapshot(&pane_id, &binding.session_id);
        // First, deactivate the old input handler and retain the read-only viewport binding: If the
        // original terminal has focus, transfer it to the Root anchor point. Then, always record
        // the current focus (including scenarios where the Tab key on the keyboard triggers the
        // reconnect button), to avoid continuing to use the old anchor point.
        self.retire_pane_input_handler_for_history(
            &binding.session_id,
            Some(binding.clone()),
            window,
            cx,
        );
        self.remember_reconnect_pane_focus_intent(
            tab_id.clone(),
            pane_id.clone(),
            binding.session_id.clone(),
            window,
            cx,
        );
        let sessions = Arc::clone(&self.services.sessions);
        let executor = self.services.executor.clone();
        let task_pane = pane_id.clone();
        let task_tab = tab_id.clone();
        let completion_session_id = binding.session_id.clone();
        let completion_pane = pane_id.clone();
        let completion_tab = tab_id.clone();
        let host_key_retry = match &target {
            SessionTarget::Ssh(target) => Some(super::host_key::HostKeyRetry {
                tab_id: tab_id.clone(),
                pane_id: pane_id.clone(),
                generation: self
                    .workspace_restore_generations
                    .get(&pane_id)
                    .copied()
                    .unwrap_or_default(),
                target: target.clone(),
                new_tab: false,
                lease: host_key_lease,
                reconnect_binding: Some(binding.clone()),
            }),
            _ => None,
        };
        let window_handle = window.window_handle();
        let this = cx.weak_entity();
        self.refresh_workspace_views(cx);
        cx.spawn(async move |_, cx| {
            let result = executor
                .run(move |task_cancellation| async move {
                    cancellation.install(task_cancellation.clone());
                    if task_cancellation.is_cancelled() {
                        return Err(AppError::cancelled("终端重新连接已取消"));
                    }
                    let before = read_live_observation(
                        Arc::clone(&sessions),
                        binding.session_id.clone(),
                        binding.owner.clone(),
                        target.clone(),
                    )
                    .await?;
                    match operation {
                        SessionOperationKind::Restart => {
                            validate_restart_before(
                                &before, &binding, &target, &task_tab, &task_pane,
                            )?;
                        }
                        SessionOperationKind::Reconnect => {
                            validate_reconnect_before(
                                &before, &binding, &target, &task_tab, &task_pane,
                            )?;
                        }
                    }
                    if task_cancellation.is_cancelled() {
                        return Err(AppError::cancelled("终端重新连接已取消"));
                    }

                    let acknowledged = match operation {
                        SessionOperationKind::Restart => {
                            sessions
                                .restart_cancellable(
                                    binding.session_id.clone(),
                                    task_cancellation.clone(),
                                )
                                .await?
                        }
                        SessionOperationKind::Reconnect => {
                            sessions
                                .reconnect_cancellable(
                                    binding.session_id.clone(),
                                    task_cancellation.clone(),
                                )
                                .await?
                        }
                    };
                    if acknowledged.session_id != binding.session_id
                        || acknowledged.owner != binding.owner
                        || acknowledged.target != target
                        || acknowledged.lifecycle != SessionLifecycle::Running
                        || acknowledged.exit_status.is_some()
                    {
                        return Err(AppError::conflict(
                            "重新连接返回了不同的会话身份、目标或状态",
                        ));
                    }

                    let after = read_live_observation(
                        sessions,
                        binding.session_id.clone(),
                        binding.owner.clone(),
                        target.clone(),
                    )
                    .await?;
                    validate_reconnected_after(&after, &before, &binding, &target)?;
                    Ok(after)
                })
                .await;
            let host_key_issue = result
                .as_ref()
                .err()
                .and_then(super::host_key::issue_from_error);
            let completed = this.update(cx, |root, cx| {
                if let Some(outcome) = root.session_reconnect.finish_attempt(attempt_id, result) {
                    if let ReconnectResultState::Failed(message) = outcome {
                        root.status = Some(message.into());
                    }
                    // finish_attempt has been released; it is currently busy. Only after an asynchronous reread of the new generation can the input handler be restored to a usable state.
                    root.request_snapshot_binding_reconcile(
                        completion_tab,
                        completion_pane,
                        completion_session_id,
                        cx,
                    );
                    root.refresh_workspace_views(cx);
                    root.refresh_proxy_panel(cx);
                    cx.notify();
                    true
                } else {
                    false
                }
            });
            if matches!(completed, Ok(true))
                && let (Some(issue), Some(retry)) = (host_key_issue, host_key_retry)
            {
                let root = this.clone();
                let _ = cx.update_window(window_handle, move |_, window, app| {
                    let _ = root.update(app, |root, cx| {
                        root.present_host_key_issue(issue, retry, window, cx)
                    });
                });
            }
        })
        .detach();
    }

    /// After writing the fingerprint, first read the failed status of the same session. Then, initiate the reconnection of the original pane during the refresh of the receipt, to avoid using the old lifecycle before reconnection.
    ///
    /// @author kongweiguang
    pub(super) fn resume_reconnect_after_host_trust(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        binding: UiSessionBinding,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.workspace_runtime.pane(&pane_id) else {
            return;
        };
        let Some(target) = pane.target.clone() else {
            return;
        };
        if pane.tab_id != tab_id
            || pane.session_id.as_ref() != Some(&binding.session_id)
            || pane.phase != RuntimePanePhase::Ready
        {
            return;
        }
        let expected_target = target.clone();
        let sessions = Arc::clone(&self.services.sessions);
        let executor = self.services.executor.clone();
        let read_binding = binding.clone();
        let window_handle = window.window_handle();
        cx.spawn(async move |root, cx| {
            let result = executor
                .run(move |_| async move {
                    read_live_observation(
                        sessions,
                        read_binding.session_id.clone(),
                        read_binding.owner.clone(),
                        target,
                    )
                    .await
                })
                .await;
            let _ = cx.update_window(window_handle, |_, window, app| {
                let _ = root.update(app, |root, cx| {
                    let pane_current = root.workspace_runtime.pane(&pane_id).is_some_and(|pane| {
                        pane.tab_id == tab_id
                            && pane.phase == RuntimePanePhase::Ready
                            && pane.session_id.as_ref() == Some(&binding.session_id)
                            && pane.target.as_ref() == Some(&expected_target)
                    });
                    if !pane_current {
                        return;
                    }
                    let observation = match result {
                        Ok(observation)
                            if observation.session_generation == binding.session_generation =>
                        {
                            observation
                        }
                        Ok(_) => {
                            root.status = Some(crate::locale::text(
                                "会话已变化，未继续重连。",
                                "The session changed; reconnection was not resumed.",
                            ));
                            cx.notify();
                            return;
                        }
                        Err(error) => {
                            root.status = Some(error.public_message().to_owned().into());
                            cx.notify();
                            return;
                        }
                    };
                    // Register a new refresh ticket in the same synchronization callback, install an observer, and restart the reconnect process after eliminating the old refresh tickets from the concurrency.
                    let ticket = root.session_reconnect.begin_refresh(
                        &pane_id,
                        binding.session_id.clone(),
                        binding.owner.clone(),
                        expected_target,
                    );
                    root.session_reconnect
                        .finish_refresh(&pane_id, ticket, Ok(observation));
                    root.reconnect_workspace_pane(tab_id, pane_id, binding, window, cx);
                });
            });
        })
        .detach();
    }

    /// The cancel button only marks the binding/attempt; the service still shows “canceling” until it receives the token and completes the resource reclaim.
    pub(super) fn cancel_session_reconnect(
        &mut self,
        pane_id: PaneId,
        binding: UiSessionBinding,
        attempt_id: u64,
        cx: &mut Context<Self>,
    ) {
        if self
            .session_reconnect
            .cancel_attempt(&pane_id, &binding, attempt_id)
        {
            self.refresh_workspace_views(cx);
            cx.notify();
        }
    }

    /// Explicitly cancel the background automatic reconnection of this panel; after completion, read the real-time status again, so that the title bar returns to a state where manual reconnection is possible.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_auto_reconnect(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
        binding: UiSessionBinding,
        cx: &mut Context<Self>,
    ) {
        let Some((incarnation, session_id)) =
            self.session_reconnect.begin_auto_cancel(&pane_id, &binding)
        else {
            return;
        };
        self.refresh_workspace_views(cx);
        cx.notify();
        let sessions = Arc::clone(&self.services.sessions);
        let executor = self.services.executor.clone();
        let this = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            let result = executor
                .run(move |_| async move { sessions.cancel_auto_reconnect(session_id).await })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.session_reconnect
                    .finish_auto_cancel(&pane_id, incarnation);
                if let Err(error) = result {
                    root.status = Some(error.public_message().to_owned().into());
                }
                root.refresh_session_reconnect_state(tab_id, pane_id, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Only those closed notifications that still belong to the same tab/pane/session/target can maintain their original read-only status and be marked as completed.
    ///
    /// @author kongweiguang
    pub(super) fn record_closed_session_for_container_panel(
        &mut self,
        tab_id: &TabId,
        pane_id: &PaneId,
        session_id: &SessionId,
    ) {
        let Some(pane) = self.workspace_runtime.pane(pane_id) else {
            return;
        };
        let Some(target) = matching_closed_target(
            &pane.tab_id,
            pane.session_id.as_ref(),
            pane.target.as_ref(),
            pane.phase,
            tab_id,
            session_id,
        ) else {
            return;
        };
        self.session_reconnect
            .record_closed_observation(tab_id, pane_id, session_id, target);
    }

    /// It has been verified that the refresh confirmation message still belongs to the current runtime environment. Therefore, there is no need to use UI projection to replace the session service’s authoritative data.
    fn workspace_pane_matches(
        &self,
        tab_id: &TabId,
        pane_id: &PaneId,
        ticket: &RefreshTicket,
    ) -> bool {
        self.workspace_runtime.pane(pane_id).is_some_and(|pane| {
            pane.tab_id == *tab_id
                && pane.phase == RuntimePanePhase::Ready
                && pane.session_id.as_ref() == Some(&ticket.session_id)
                && pane.target.as_ref() == Some(&ticket.target)
                && self
                    .session_reconnect
                    .panes
                    .get(pane_id)
                    .is_some_and(|state| {
                        state.incarnation == ticket.incarnation
                            && state.refresh_revision == ticket.revision
                    })
        })
    }
}

/// Provide a unique authoritative target for the "Closed" event using the runtime pane, and reject any late session or pane generations from receiving receipts.
///
/// @author kongweiguang
fn matching_closed_target<'a>(
    runtime_tab_id: &TabId,
    runtime_session_id: Option<&SessionId>,
    runtime_target: Option<&'a SessionTarget>,
    phase: RuntimePanePhase,
    receipt_tab_id: &TabId,
    receipt_session_id: &SessionId,
) -> Option<&'a SessionTarget> {
    if phase == RuntimePanePhase::Ready
        && runtime_tab_id == receipt_tab_id
        && runtime_session_id == Some(receipt_session_id)
    {
        runtime_target
    } else {
        None
    }
}

/// Only the provided stable session ID is checked. It is required that the actual owner/target matches the filter conditions exactly.
async fn read_live_observation(
    sessions: Arc<dyn SessionService>,
    session_id: SessionId,
    owner: SessionOwner,
    target: SessionTarget,
) -> Result<ReconnectObservation, AppError> {
    let listed = sessions
        .list(SessionFilter {
            owner: Some(owner.clone()),
            target: Some(target.clone()),
        })
        .await?;
    let info = listed
        .into_iter()
        .find(|info| info.session_id == session_id)
        .ok_or_else(|| AppError::conflict("终端会话 owner 或连接目标已变化"))?;
    if info.session_id != session_id || info.owner != owner || info.target != target {
        return Err(AppError::conflict("终端会话 owner 或连接目标已变化"));
    }
    let context = sessions
        .terminal_command_context(session_id.clone())
        .await?;
    if context.session_id != session_id || context.owner != owner {
        return Err(AppError::conflict("终端会话 generation 查询已失效"));
    }
    let reconnect_status = sessions
        .reconnect_status(session_id)
        .await
        .unwrap_or_default();
    Ok(ReconnectObservation {
        info,
        session_generation: context.session_generation,
        reconnect_status,
    })
}

/// Reconnect only accepts services whose original session has been closed/expired. Changes in the target, owner, or generation are not allowed.
///
/// @author kongweiguang
fn validate_reconnect_before(
    observation: &ReconnectObservation,
    binding: &UiSessionBinding,
    target: &SessionTarget,
    tab_id: &TabId,
    pane_id: &PaneId,
) -> Result<(), AppError> {
    if !observation_matches(observation, tab_id, pane_id, binding, target)
        || observation.session_generation != binding.session_generation
        || !can_reconnect(&observation.info)
    {
        return Err(AppError::conflict("终端已变化或当前生命周期不允许重连"));
    }
    Ok(())
}

/// After reconnecting to the ACK, it is confirmed that it still refers to the same session/owner/target. Additionally, the new runtime version is now available.
///
/// @author kongweiguang
fn validate_reconnected_after(
    after: &ReconnectObservation,
    before: &ReconnectObservation,
    binding: &UiSessionBinding,
    target: &SessionTarget,
) -> Result<(), AppError> {
    if after.info.session_id != binding.session_id
        || after.info.owner != binding.owner
        || after.info.target != *target
        || after.info.lifecycle != SessionLifecycle::Running
        || after.session_generation <= before.session_generation
    {
        return Err(AppError::conflict(
            "重新连接后未能确认原终端会话以新代次运行",
        ));
    }
    Ok(())
}

/// Restart only accepts requests from the current generation within the same UI session, as well as requests for Running/Exited/Failed states. Requests from late-stage menus and Starting requests are rejected.
///
/// @author kongweiguang
fn validate_restart_before(
    observation: &ReconnectObservation,
    binding: &UiSessionBinding,
    target: &SessionTarget,
    tab_id: &TabId,
    pane_id: &PaneId,
) -> Result<(), AppError> {
    if !observation_matches(observation, tab_id, pane_id, binding, target)
        || observation.session_generation != binding.session_generation
        || !can_restart(&observation.info)
    {
        return Err(AppError::conflict("终端已变化或当前生命周期不允许重启"));
    }
    Ok(())
}

/// The identity must match the Ui owner of the pane itself, as well as the entire target. It cannot be inferred from the renderer’s state string.
///
/// @author kongweiguang
fn observation_matches(
    observation: &ReconnectObservation,
    tab_id: &TabId,
    pane_id: &PaneId,
    binding: &UiSessionBinding,
    target: &SessionTarget,
) -> bool {
    observation.info.session_id == binding.session_id
        && observation.info.owner == binding.owner
        && observation.info.target == *target
        && binding.owner
            == (SessionOwner::Ui {
                tab_id: tab_id.clone(),
                pane_id: pane_id.clone(),
            })
}

/// Explicit reconnection only accepts connections that have been disconnected; the actual
/// connection is still managed by the service using the original target. Automatic reconnection is
/// still determined by the SSH-specific policies of the infrastructure, and cannot be manually
/// expanded.
///
/// @author kongweiguang
fn can_reconnect(info: &SessionInfo) -> bool {
    matches!(
        info.lifecycle,
        SessionLifecycle::Exited | SessionLifecycle::Failed
    )
}

/// Explicit restart is only supported for services that have committed to using secure identities during the Running, Exited, and Failed states of their lifecycle.
///
/// @author kongweiguang
fn can_restart(info: &SessionInfo) -> bool {
    matches!(
        info.lifecycle,
        SessionLifecycle::Running | SessionLifecycle::Exited | SessionLifecycle::Failed
    )
}

#[cfg(test)]
#[path = "../../tests/unit/root_session_reconnect.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/root_protocol_reconnect.rs"]
mod protocol_tests;

//! Russh allows for the synchronous registration of runtime resources and the repeatable, asynchronous reclaiming of those resources.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use kerminal_application::{AppError, AppResult};
use russh::client::Handle;
use tokio::{
    sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use super::{HostEndpoint, RusshHandler, RusshPeerSession, make_peer_session, russh_error};

const CLEANUP_GRACE: Duration = Duration::from_millis(500);
const MAX_ROUTE_OWNERS: usize = 256;

/// The SSH adapter has cleared the read-only status of the owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RusshConnectionCleanupStatus {
    /// Should new SSH connection requests still be accepted?
    pub accepting_connections: bool,
    /// Number of connection routes that have been established, but whose current owners have not yet released them.
    pub active_peer_owners: usize,
    /// The limited admission quota allocated for currently active or need-to-be-cleaned SSH routes.
    pub reserved_route_owners: usize,
    /// Each time a new route is accepted, it’s important to avoid situations where the same number of connections being replaced obscures any changes that occur.
    pub route_generation: u64,
    /// Number of SSH sessions waiting to be joined.
    pub pending_sessions: usize,
    /// Waiting for the number of tasks that have completed the handshake or joined the group.
    pub pending_handshakes: usize,
}

/// The JoinHandle holding the handshake task allows the caller to continue reclaiming resources even after cancellation.
pub(super) type ConnectTask = JoinHandle<Result<Handle<RusshHandler>, russh::Error>>;

struct PendingState {
    sessions: Vec<Arc<RusshPeerSession>>,
    session_ids: HashSet<usize>,
    session_reservations: HashMap<usize, Arc<RusshCleanupReservation>>,
    handshakes: HashMap<usize, Arc<PendingHandshakeCleanup>>,
}

/// Hold the admission quota until the route owner releases it, and all asynchronous cleanup tasks for that route are completed.
pub(super) struct RusshCleanupReservation {
    state: StdMutex<ReservationState>,
}

struct ReservationState {
    route_active: bool,
    pending_cleanups: usize,
    permit: Option<OwnedSemaphorePermit>,
}

impl RusshCleanupReservation {
    /// A new cleanup step for registered sessions/handshakes has been added, afin to prevent the premature return of route quotas.
    fn add_pending_cleanup(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.pending_cleanups += 1;
    }

    /// After the cleanup items are removed from the pending state, their counts are restored to normal. Quotas remain intact until the routing process is completed.
    fn complete_pending_cleanup(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.pending_cleanups = state.pending_cleanups.saturating_sub(1);
        Self::release_if_idle(&mut state);
    }

    /// The route admission is explicitly disabled, or is turned off after the last drop completes. Any remaining charges will continue to be billed by the pending owner.
    pub(super) fn finish_route(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.route_active = false;
        Self::release_if_idle(&mut state);
    }

    /// The semaphore permit will only be released after both the routing and cleanup processes are completed, to prevent excessive accumulation of resources by the owner during the cleanup process.
    fn release_if_idle(state: &mut ReservationState) {
        if !state.route_active && state.pending_cleanups == 0 {
            drop(state.permit.take());
        }
    }
}

/// Only those unfinished SSH cleanup tasks are processed. Active peers and channel wrappers are not cached.
pub(super) struct PendingRusshCleanup {
    state: StdMutex<PendingState>,
    admission: Arc<Semaphore>,
    active_peer_owners: AtomicUsize,
    route_generation: AtomicU64,
    owner_released: Notify,
}

impl PendingRusshCleanup {
    /// An empty cleanup owner is created. Active connections will only be registered after the last lease/channel owner has been released.
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(PendingState {
                sessions: Vec::new(),
                session_ids: HashSet::new(),
                session_reservations: HashMap::new(),
                handshakes: HashMap::new(),
            }),
            admission: Arc::new(Semaphore::new(MAX_ROUTE_OWNERS)),
            active_peer_owners: AtomicUsize::new(0),
            route_generation: AtomicU64::new(0),
            owner_released: Notify::new(),
        })
    }

    /// Return the cleanup status snapshot, without exposing the internal locks or SSH handles to the composition root.
    pub(super) fn status(&self, accepting_connections: bool) -> RusshConnectionCleanupStatus {
        self.prune_completed();
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        RusshConnectionCleanupStatus {
            accepting_connections,
            active_peer_owners: self.active_peer_owners.load(Ordering::Acquire),
            reserved_route_owners: MAX_ROUTE_OWNERS - self.admission.available_permits(),
            route_generation: self.route_generation.load(Ordering::Acquire),
            pending_sessions: state.sessions.len(),
            pending_handshakes: state.handshakes.len(),
        }
    }

    /// Reject any new routes that exceed the designated budget, to prevent the accumulation of unreachable SSH tasks/future requirements.
    pub(super) fn reserve(self: &Arc<Self>) -> AppResult<Arc<RusshCleanupReservation>> {
        self.prune_completed();
        let permit = Arc::clone(&self.admission)
            .try_acquire_owned()
            .map_err(|_| AppError::conflict("SSH cleanup owner capacity is exhausted"))?;
        self.route_generation.fetch_add(1, Ordering::AcqRel);
        Ok(Arc::new(RusshCleanupReservation {
            state: StdMutex::new(ReservationState {
                route_active: true,
                pending_cleanups: 0,
                permit: Some(permit),
            }),
        }))
    }

    /// Only those owners whose real join confirmations have been received will be removed from the pending list. The corresponding route quotas will also be reallocated to these owners.
    fn prune_completed(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let completed_session_ids: Vec<_> = state
            .sessions
            .iter()
            .filter(|session| session.disconnected.load(Ordering::Acquire))
            .map(|session| Arc::as_ptr(session) as usize)
            .collect();
        state
            .sessions
            .retain(|session| !session.disconnected.load(Ordering::Acquire));
        for id in completed_session_ids {
            state.session_ids.remove(&id);
            if let Some(reservation) = state.session_reservations.remove(&id) {
                reservation.complete_pending_cleanup();
            }
        }
        let completed_handshake_ids: Vec<_> = state
            .handshakes
            .iter()
            .filter(|(_, handshake)| handshake.is_complete())
            .map(|(id, _)| *id)
            .collect();
        for id in completed_handshake_ids {
            if let Some(handshake) = state.handshakes.remove(&id) {
                handshake._reservation.complete_pending_cleanup();
            }
        }
    }

    /// Record a lease lifecycle, ensuring that the service can wait for the last channel clone to be released before shutting down.
    fn owner_created(&self) {
        self.active_peer_owners.fetch_add(1, Ordering::AcqRel);
    }

    /// First, register the unfinished sessions. Then, reduce the number of owners involved, so as to prevent the system from shutting down while still using the just released resources.
    fn owner_released(&self) {
        self.active_peer_owners.fetch_sub(1, Ordering::AcqRel);
        self.owner_released.notify_waiters();
    }

    /// Cancel and retain the unfinished routing sessions simultaneously. Replicate them using Arc identity.
    pub(super) fn retain_sessions(
        &self,
        sessions: &[Arc<RusshPeerSession>],
        reservation: &Arc<RusshCleanupReservation>,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for session in sessions {
            if session.disconnected.load(Ordering::Acquire) {
                continue;
            }
            session.transport_cancel.cancel();
            let id = Arc::as_ptr(session) as usize;
            if state.session_ids.insert(id) {
                reservation.add_pending_cleanup();
                state.sessions.push(Arc::clone(session));
            }
            state
                .session_reservations
                .entry(id)
                .or_insert_with(|| Arc::clone(reservation));
        }
    }

    /// If the caller cancels or the future is discarded, only the ongoing handshake tasks will be retained.
    fn retain_handshake(&self, handshake: Arc<PendingHandshakeCleanup>) {
        handshake.cancel();
        if handshake.is_complete() {
            return;
        }
        let id = Arc::as_ptr(&handshake) as usize;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let std::collections::hash_map::Entry::Vacant(entry) = state.handshakes.entry(id) {
            handshake._reservation.add_pending_cleanup();
            entry.insert(handshake);
        }
    }

    /// Check whether there are still retired sessions that need to be reclaimed or handshake operations that have been canceled. This prevents additional asynchronous scheduling during hot paths with an empty queue.
    ///
    /// @author kongweiguang
    pub(super) fn has_pending(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        !state.sessions.is_empty() || !state.handshakes.is_empty()
    }

    /// No waiting is required for quickly terminating interrupted sessions and ending failed connections `JoinHandle`. This prevents healthy hosts from being blocked by those malfunctioning hosts that refuse to connect.
    ///
    /// @author kongweiguang
    pub(super) async fn reap_finished_now(&self) {
        self.prune_completed();
        let handshakes = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            state.handshakes.values().cloned().collect::<Vec<_>>()
        };
        let mut finished_late_sessions = Vec::new();
        for handshake in handshakes {
            if let Some(session) = handshake.try_reap_finished_now().await {
                finished_late_sessions.push((handshake, session));
            }
        }
        if !finished_late_sessions.is_empty() {
            let mut joins = tokio::task::JoinSet::new();
            let quick_deadline = tokio::time::Instant::now() + CLEANUP_GRACE;
            for (handshake, session) in finished_late_sessions {
                joins.spawn(async move {
                    let _ = super::disconnect_one_session_until(
                        &session,
                        "Kerminal SSH late cancelled handshake cleanup",
                        quick_deadline,
                        quick_deadline,
                    )
                    .await;
                    if session.disconnected.load(Ordering::Acquire) {
                        handshake.complete.store(true, Ordering::Release);
                    }
                });
            }
            while joins.join_next().await.is_some() {}
        }
        self.prune_completed();
    }

    /// During the runtime, reclaim the canceled handshakes and sessions left after the last Drop.
    /// Promptly return the 256 routing quota and close late connections. First, perform zero-wait
    /// rapid reclaiming, then concurrently close the remaining items to prevent a single blackhole
    /// host from starving out the remaining completed tasks.
    ///
    /// @author kongweiguang
    pub(super) async fn reap_pending_until(&self, deadline: tokio::time::Instant) {
        self.reap_finished_now().await;
        let (sessions, handshakes) = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            (
                state.sessions.clone(),
                state.handshakes.values().cloned().collect::<Vec<_>>(),
            )
        };
        let mut joins = tokio::task::JoinSet::new();
        for session in sessions {
            if session.disconnected.load(Ordering::Acquire) {
                continue;
            }
            joins.spawn(async move {
                let graceful_deadline = deadline.checked_sub(CLEANUP_GRACE).unwrap_or(deadline);
                let _ = super::disconnect_one_session_until(
                    &session,
                    "Kerminal SSH runtime cleanup",
                    graceful_deadline,
                    deadline,
                )
                .await;
            });
        }
        for handshake in handshakes {
            if handshake.is_complete() {
                continue;
            }
            joins.spawn(async move {
                let _ = handshake.close_until(deadline).await;
            });
        }
        while joins.join_next().await.is_some() {}
        self.prune_completed();
    }

    /// Wait for all lease/channel owners to release their resources, then try the handshake and session cleanup again, using the same absolute duration.
    pub(super) async fn drain_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        while self.active_peer_owners.load(Ordering::Acquire) != 0 {
            let released = self.owner_released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if self.active_peer_owners.load(Ordering::Acquire) == 0 {
                break;
            }
            tokio::time::timeout_at(deadline, released)
                .await
                .map_err(|_| AppError::timeout("SSH lease owners did not quiesce"))?;
        }

        let mut first_error = None;
        let sessions = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .sessions
            .clone();
        for session in sessions.iter().rev() {
            if session.disconnected.load(Ordering::Acquire) {
                continue;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(
                    first_error.unwrap_or_else(|| AppError::timeout("SSH cleanup deadline"))
                );
            }
            let graceful_deadline = deadline.checked_sub(CLEANUP_GRACE).unwrap_or(deadline);
            if let Err(error) = super::disconnect_one_session_until(
                session,
                "Kerminal SSH service shutdown",
                graceful_deadline,
                deadline,
            )
            .await
            {
                first_error.get_or_insert(error);
            }
        }

        let handshakes: Vec<_> = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .handshakes
            .values()
            .cloned()
            .collect();
        for handshake in handshakes {
            // Handshakes that have been confirmed by other owners as having ended no longer require any remaining budget. This is consistent with the previous session’s requirements.
            if handshake.is_complete() {
                continue;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(
                    first_error.unwrap_or_else(|| AppError::timeout("SSH cleanup deadline"))
                );
            }
            if let Err(error) = handshake.close_until(deadline).await {
                first_error.get_or_insert(error);
            }
        }

        self.prune_completed();
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !state.sessions.is_empty() || !state.handshakes.is_empty() {
            return Err(
                first_error.unwrap_or_else(|| AppError::timeout("SSH cleanup remains pending"))
            );
        }
        // The remaining owners being empty indicates that all errors recorded during the process
        // correspond to tasks that have already been joined. Specific error details are retained
        // for further analysis. It is not recommended to attempt to exit the system by blocking
        // resources, restarting plugins, or updating components.
        Ok(())
    }
}

impl Drop for PendingRusshCleanup {
    /// When the last service owner releases abnormally, the underlying I/O is canceled synchronously. For normal paths, it is still necessary to call shutdown_until before completing the join process.
    fn drop(&mut self) {
        let state = self
            .state
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner());
        for session in &state.sessions {
            session.transport_cancel.cancel();
        }
        for handshake in state.handshakes.values() {
            handshake.cancel();
        }
    }
}

/// The final Drop owner is shared by all terminal, exec, SFTP, and tunnel peer clones.
pub(super) struct RusshPeerLifetimeOwner {
    cleanup: Arc<PendingRusshCleanup>,
    reservation: Arc<RusshCleanupReservation>,
    sessions: Vec<Arc<RusshPeerSession>>,
    closed: Arc<AtomicBool>,
    released: AtomicBool,
}

impl RusshPeerLifetimeOwner {
    /// Count each route once, and make this information available to all peer/channels that clone that route.
    pub(super) fn new(
        cleanup: Arc<PendingRusshCleanup>,
        reservation: Arc<RusshCleanupReservation>,
        sessions: Vec<Arc<RusshPeerSession>>,
        closed: Arc<AtomicBool>,
    ) -> Arc<Self> {
        cleanup.owner_created();
        Arc::new(Self {
            cleanup,
            reservation,
            sessions,
            closed,
            released: AtomicBool::new(false),
        })
    }

    /// The active owner count will only be released after all related Russh task handles have been completed.
    pub(super) fn mark_closed(&self) {
        if self
            .sessions
            .iter()
            .all(|session| session.disconnected.load(Ordering::Acquire))
        {
            self.closed.store(true, Ordering::Release);
            self.reservation.finish_route();
            self.release_once();
        }
    }

    /// Idempotent release of the unique active peer count, supporting both explicit close and last-drop cleanup methods.
    fn release_once(&self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            self.cleanup.owner_released();
        }
    }
}

impl Drop for RusshPeerLifetimeOwner {
    /// When the last clone is dropped, the synchronization is canceled and the unfinished session is transferred. No background tasks are created to handle the situation without involving the owner.
    fn drop(&mut self) {
        if !self
            .sessions
            .iter()
            .all(|session| session.disconnected.load(Ordering::Acquire))
        {
            self.cleanup
                .retain_sessions(&self.sessions, &self.reservation);
        } else {
            self.closed.store(true, Ordering::Release);
        }
        self.reservation.finish_route();
        self.release_once();
    }
}

/// The routing guard retains the session during the handshake process. If there is a failure, the session will be terminated, and the route owner will be notified to close the route accordingly.
pub(super) struct SessionSetGuard {
    cleanup: Arc<PendingRusshCleanup>,
    reservation: Arc<RusshCleanupReservation>,
    sessions: Vec<Arc<RusshPeerSession>>,
    armed: bool,
}

impl SessionSetGuard {
    /// An empty routing guard is created. The dropped paths are only registered synchronously; no cleanup tasks are performed to remove them from the system.
    pub(super) fn new(
        cleanup: Arc<PendingRusshCleanup>,
        reservation: Arc<RusshCleanupReservation>,
    ) -> Self {
        Self {
            cleanup,
            reservation,
            sessions: Vec::new(),
            armed: true,
        }
    }

    /// Take control of the connected hop before the next possible cancelable await.
    pub(super) fn push(&mut self, session: Arc<RusshPeerSession>) {
        self.sessions.push(session);
    }

    /// Sessions are borrowed in the order of their routing. When cleaning up, the bounce nodes will be closed in the reverse order.
    pub(super) fn sessions(&self) -> &[Arc<RusshPeerSession>] {
        &self.sessions
    }

    /// The entire routing process is handed over to the next owner. During the transition period, no asynchronous lifecycle gaps are allowed to occur.
    pub(super) fn into_sessions(mut self) -> Vec<Arc<RusshPeerSession>> {
        self.armed = false;
        std::mem::take(&mut self.sessions)
    }
}

impl Drop for SessionSetGuard {
    /// When canceling the route, all unfinished Russh handles will be retained, and the last Arc will not be discarded.
    fn drop(&mut self) {
        if self.armed {
            self.cleanup
                .retain_sessions(&self.sessions, &self.reservation);
            self.reservation.finish_route();
        }
    }
}

/// It represents a Tokio JoinHandle associated with a handshake task. It also refers to the Russh session that has been successfully established but yet to be closed.
pub(super) struct PendingHandshakeCleanup {
    _reservation: Arc<RusshCleanupReservation>,
    endpoint: HostEndpoint,
    decision_error: Arc<StdMutex<Option<AppError>>>,
    transport_cancel: CancellationToken,
    state: Mutex<HandshakeState>,
    complete: AtomicBool,
}

enum HandshakeState {
    Running(ConnectTask),
    Connected(Arc<RusshPeerSession>),
    Complete,
}

impl PendingHandshakeCleanup {
    /// Exclusively receive the `'static` handshake task before the caller times out or cancels it.
    pub(super) fn new(
        reservation: Arc<RusshCleanupReservation>,
        endpoint: HostEndpoint,
        decision_error: Arc<StdMutex<Option<AppError>>>,
        transport_cancel: CancellationToken,
        task: ConnectTask,
    ) -> Arc<Self> {
        Arc::new(Self {
            _reservation: reservation,
            endpoint,
            decision_error,
            transport_cancel,
            state: Mutex::new(HandshakeState::Running(task)),
            complete: AtomicBool::new(false),
        })
    }

    /// Waiting for the handshake result; both locking and waiting are subject to the same absolute deadline. If the timeout occurs, only the waiting process will be terminated, and the JoinHandle will not be discarded.
    ///
    /// @author kongweiguang
    pub(super) async fn session_until(
        &self,
        deadline: tokio::time::Instant,
    ) -> AppResult<Option<Arc<RusshPeerSession>>> {
        let mut state = tokio::time::timeout_at(deadline, self.state.lock())
            .await
            .map_err(|_| AppError::timeout("SSH handshake cleanup state lock"))?;
        match &mut *state {
            HandshakeState::Connected(session) => return Ok(Some(Arc::clone(session))),
            HandshakeState::Complete => return Ok(None),
            HandshakeState::Running(_) => {}
        }
        let joined = {
            let HandshakeState::Running(task) = &mut *state else {
                unreachable!("handshake state changed while mutex was held")
            };
            match tokio::time::timeout_at(deadline, &mut *task).await {
                Ok(joined) => joined,
                Err(_) => return Err(AppError::timeout("SSH handshake task")),
            }
        };
        match joined {
            Ok(Ok(handle)) => {
                let session =
                    make_peer_session(handle, &self.endpoint, self.transport_cancel.clone());
                *state = HandshakeState::Connected(Arc::clone(&session));
                Ok(Some(session))
            }
            Ok(Err(error)) => {
                *state = HandshakeState::Complete;
                self.complete.store(true, Ordering::Release);
                Err(self.map_connect_error(error))
            }
            Err(error) => {
                *state = HandshakeState::Complete;
                self.complete.store(true, Ordering::Release);
                Err(AppError::infrastructure_with_source(
                    "SSH handshake task could not be joined",
                    error,
                ))
            }
        }
    }

    /// Cancel the transport before registration. The reserved JoinHandle can still be drained later.
    pub(super) fn cancel(&self) {
        self.transport_cancel.cancel();
    }

    /// Determine whether the handshake task and the associated Russh session have both been completed.
    pub(super) fn is_complete(&self) -> bool {
        self.complete.load(Ordering::Acquire)
    }

    /// Non-blocking mechanism to check whether the handshake task has completed. If it is completed, the session will be immediately joined, and the status will be returned to the caller. If there are any late sessions, they will be returned to the caller, causing the connection to be terminated.
    ///
    /// @author kongweiguang
    async fn try_reap_finished_now(&self) -> Option<Arc<RusshPeerSession>> {
        if self.is_complete() {
            return None;
        }
        let Ok(mut state) = self.state.try_lock() else {
            return None;
        };
        match &mut *state {
            HandshakeState::Complete => {
                self.complete.store(true, Ordering::Release);
                None
            }
            HandshakeState::Connected(session) => {
                if session.disconnected.load(Ordering::Acquire) {
                    *state = HandshakeState::Complete;
                    self.complete.store(true, Ordering::Release);
                    None
                } else {
                    Some(Arc::clone(session))
                }
            }
            HandshakeState::Running(task) => {
                if !task.is_finished() {
                    return None;
                }
                match task.await {
                    Ok(Ok(handle)) => {
                        let session = make_peer_session(
                            handle,
                            &self.endpoint,
                            self.transport_cancel.clone(),
                        );
                        *state = HandshakeState::Connected(Arc::clone(&session));
                        Some(session)
                    }
                    Ok(Err(_)) | Err(_) => {
                        *state = HandshakeState::Complete;
                        self.complete.store(true, Ordering::Release);
                        None
                    }
                }
            }
        }
    }

    /// Clean up any abandoned sessions, and close any successfully completed sessions within the same deadline.
    ///
    /// The handshake task will not leave any session or socket after this join process ends. Its
    /// failure simply indicates that the connection was not established during this process. If it
    /// is still considered a resource that needs to be cleaned up, desktop exits, plugin restarts,
    /// and updated installations will be blocked by the replay errors of the closed tasks. Only
    /// those handshakes that are still running and have not yet been joined will retain the ability
    /// to retry due to timeout errors.
    ///
    /// @author kongweiguang
    pub(super) async fn close_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        let session = match self.session_until(deadline).await {
            Ok(session) => session,
            Err(error) => {
                if self.is_complete() {
                    if self.transport_cancel.is_cancelled() {
                        tracing::debug!(
                            code = error.public_code().as_str(),
                            "cancelled SSH handshake task finished after join; no session remains"
                        );
                    } else {
                        tracing::warn!(
                            code = error.public_code().as_str(),
                            "SSH handshake task ended with an error after join; no session remains"
                        );
                    }
                    return Ok(());
                }
                return Err(error);
            }
        };
        let Some(session) = session else {
            return Ok(());
        };
        if session.disconnected.load(Ordering::Acquire) {
            self.complete.store(true, Ordering::Release);
            return Ok(());
        }
        let graceful_deadline = deadline.checked_sub(CLEANUP_GRACE).unwrap_or(deadline);
        let result = super::disconnect_one_session_until(
            &session,
            "Kerminal abandoned SSH handshake",
            graceful_deadline,
            deadline,
        )
        .await;
        if session.disconnected.load(Ordering::Acquire) {
            self.complete.store(true, Ordering::Release);
        }
        result
    }

    /// Internal decision-making errors, such as issues with serializing public keys, are recorded
    /// in the handler’s logs. All other KEX/network-related failures are categorized under the
    /// general SSH errors. Host keys are already trusted by default, so no error types will be
    /// modified based on observed states.
    fn map_connect_error(&self, error: russh::Error) -> AppError {
        if let Some(error) = self
            .decision_error
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
        {
            return error;
        }
        russh_error("SSH key exchange failed", error)
    }
}

/// The connections that have been canceled or discarded will be transferred to the service cleanup owner for handling.
pub(super) struct HandshakeRegistrationGuard {
    cleanup: Arc<PendingRusshCleanup>,
    handshake: Arc<PendingHandshakeCleanup>,
    armed: bool,
}

impl HandshakeRegistrationGuard {
    /// Protects the entire lifecycle period from the initial handshake with the router task until the session is successfully handed over to the routing owner.
    pub(super) fn new(
        cleanup: Arc<PendingRusshCleanup>,
        handshake: Arc<PendingHandshakeCleanup>,
    ) -> Self {
        Self {
            cleanup,
            handshake,
            armed: true,
        }
    }

    /// After the task fails or the session is transferred to another party, the handshake registration mechanism is terminated.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }

    /// Before returning a timeout error, transfer the still running handshake tasks to the service for cleanup by the owner.
    pub(super) fn retain(&mut self) {
        if self.armed {
            self.cleanup.retain_handshake(Arc::clone(&self.handshake));
            self.armed = false;
        }
    }
}

impl Drop for HandshakeRegistrationGuard {
    /// The cancellation of the Rust future does not stop the russh task from continuing to run. Therefore, the task owners that can be joined remain synchronized.
    fn drop(&mut self) {
        if self.armed {
            self.cleanup.retain_handshake(Arc::clone(&self.handshake));
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ssh_cleanup.rs"]
mod tests;

//! Separate ordered input and resource control queues by terminal session.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use kerminal_core::model::{
    identity::SessionId,
    sessions::{SessionOwner, TerminalSize},
};
use kerminal_core::sessions::{UiInputProjection, UiSessionBinding, UiTerminalInputRequest};
use kerminal_terminal::input::TerminalInputEvent;

use super::command_line_projection::CommandLineInputTicket;
use super::command_suggestions::TerminalSuggestionAcceptance;
use kerminal_core::model::commands::SuggestionQueryMode;

const MAX_WHEEL_BATCH_EVENTS: usize = 256;
const MAX_WHEEL_BATCH_BYTES: usize = 8 * 1024;
const MAX_PLAIN_TEXT_BATCH: usize = 32;
const BATCH_STOPPED: usize = MAX_PLAIN_TEXT_BATCH + 1;

/// Characters that have already been dequeued can still be revoked from the closed process. By placing the admission cursor and cancel bit in the same atomic value, we can avoid race conditions between checking and starting to write data.
#[derive(Default)]
pub(super) struct PlainTextDispatch(AtomicUsize);

impl PlainTextDispatch {
    /// It uses the same atomic cursor as for canceling conflicts. Only those background tasks that have already obtained the right to access the current item can perform this operation.
    ///
    /// @author kongweiguang
    pub(super) fn begin_next(&self) -> bool {
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |next| {
                (next < MAX_PLAIN_TEXT_BATCH).then_some(next + 1)
            })
            .is_ok()
    }

    /// After the closure fails, the original bindings may be restored. However, the receipts from the previous batch cannot overwrite the state after the restoration.
    ///
    /// @author kongweiguang
    pub(super) fn is_stopped(&self) -> bool {
        self.0.load(Ordering::Acquire) == BATCH_STOPPED
    }

    /// Return the number of items that have already been processed, and include those characters that have not yet been dispatched in the batch. Repeated cancellations will not be counted twice.
    ///
    /// @author kongweiguang
    fn stop(&self) -> usize {
        self.0.swap(BATCH_STOPPED, Ordering::AcqRel)
    }
}

/// Small batches continue to use individual in-transit slots, and the cancelable boundaries are handed over to the shared executor along with the original input.
pub(super) struct PlainTextBatch {
    pub(super) dispatch: Arc<PlainTextDispatch>,
    pub(super) following: Vec<UiInputWork>,
}

/// Focus notifications and release events do not alter the edited content. Other protocol inputs, however, may potentially change the state of the Shell row.
fn input_can_change_editing(event: &TerminalInputEvent) -> bool {
    use kerminal_terminal::input::KeyPhase;

    match event {
        TerminalInputEvent::Focus(_) => false,
        TerminalInputEvent::Key(key) | TerminalInputEvent::KeyWithText { event: key, .. }
            if key.phase == KeyPhase::Release =>
        {
            false
        }
        _ => true,
    }
}

/// It ensures order within the same session, allows parallel processing across sessions, and simultaneously limits the queue memory and the number of active writes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SessionQueueLimits {
    pub per_session_commands: usize,
    pub total_commands: usize,
    pub total_input_bytes: usize,
    pub concurrent_sessions: usize,
}

impl Default for SessionQueueLimits {
    /// The default budget follows the existing global limit, while leaving some space for individual slow connections to avoid blocking other sessions.
    fn default() -> Self {
        Self {
            per_session_commands: 128,
            total_commands: 512,
            total_input_bytes: 1_048_576,
            concurrent_sessions: 8,
        }
    }
}

/// Input via keyboard and mouse, scrolling, and size updates are all queued by session. These operations are coordinated independently by the workspace reducer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SessionWork {
    Input {
        event: TerminalInputEvent,
        origin: InputOrigin,
    },
    UiInput(Box<UiInputWork>),
    WheelInputBatch(WheelInputBatch),
    Scroll {
        binding: UiSessionBinding,
        lines: i32,
    },
    ScrollTo {
        binding: UiSessionBinding,
        offset: usize,
    },
    /// The automatic scrolling of the edge when dragging selects a gesture and a request generation is required for the ACK to confirm the corresponding new snapshot.
    SelectionScroll {
        binding: UiSessionBinding,
        offset: usize,
        gesture_id: u64,
        request_id: u64,
    },
    Resize {
        binding: UiSessionBinding,
        size: TerminalSize,
    },
    /// The "Exited/Failed" status only affects the engine grid configuration, and does not indicate or confirm any changes in the size of PTY transports.
    HistoryResize {
        binding: UiSessionBinding,
        size: TerminalSize,
    },
}

/// Treat the entire “owner-bound” data as a single queue allocation unit. This ensures that all data transmitted from SessionCommand to FIFO comes from the same box.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct UiInputWork {
    pub request: UiTerminalInputRequest,
    pub acceptance: Option<SuggestionAcceptanceWrite>,
    pub command_line_ticket: Option<CommandLineInputTicket>,
    pub origin: InputOrigin,
    pub(super) wheel_input: bool,
    /// The text entry marked by pane, the IME submission, and the program-generated input all maintain their separate allocation methods.
    pub(super) plain_text_origin: bool,
    /// Acceptance-metrics-only correlation; never crosses the application/session API.
    #[cfg(feature = "acceptance-metrics")]
    pub echo_probe_id: Option<String>,
}

impl UiInputWork {
    /// Initialize inputs that have not yet been admitted; recalculate tickets and sources at the admission point. The feature-only echo ID remains in the UI FIFO and does not enter the application DTO.
    ///
    /// @author kongweiguang
    pub(super) fn new(
        request: UiTerminalInputRequest,
        acceptance: Option<SuggestionAcceptanceWrite>,
    ) -> Self {
        Self {
            request,
            acceptance,
            command_line_ticket: None,
            origin: InputOrigin::Direct,
            wheel_input: false,
            plain_text_origin: false,
            #[cfg(feature = "acceptance-metrics")]
            echo_probe_id: None,
        }
    }

    /// Mark the source of the scroll wheel, so that each individual batch can maintain the same direction of button presses and their respective mouse coordinates.
    ///
    /// @author kongweiguang
    pub(super) fn new_wheel(request: UiTerminalInputRequest) -> Self {
        let mut work = Self::new(request, None);
        work.wheel_input = true;
        work
    }

    /// Only one printable ASCII character per batch is allowed, to avoid crossing the boundaries of independent receipts for events such as Enter, IME, Kitty, CAS, or diagnostic probes.
    ///
    /// @author kongweiguang
    fn is_batchable_plain_text(&self) -> bool {
        #[cfg(feature = "acceptance-metrics")]
        if self.echo_probe_id.is_some() {
            return false;
        }
        self.plain_text_origin
            && !self.wheel_input
            && self.acceptance.is_none()
            && self.origin == InputOrigin::Direct
            && self.request.expected_context.is_none()
            && matches!(&self.request.binding.owner, SessionOwner::Ui { .. })
            && matches!(&self.request.event, TerminalInputEvent::Text(text)
                if matches!(text.as_bytes(), [b' '..=b'~']))
    }
}

/// Only consecutive wheel events under the same owner are collected together. The original coordinates, directions, and modifiers for each step are retained.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct WheelInputBatch {
    pub binding: UiSessionBinding,
    pub events: Vec<TerminalInputEvent>,
}

/// It is a proposal to replace a single CAS step in the plan. The next step will only be added to the queue after the previous step receives a successful ACK.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SuggestionAcceptanceWrite {
    pub acceptance: TerminalSuggestionAcceptance,
    pub event_index: usize,
    pub mode: SuggestionQueryMode,
}

/// The broadcast source indicates “generation”. You can stop or cancel the process only for those inputs that have not yet been sent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum InputOrigin {
    Direct,
    Broadcast(u64),
}

/// Operations that have been retrieved from the FIFO. Each SessionId can have at most one such operation executing at the same time.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ReadySessionWork {
    pub session_id: SessionId,
    pub work: SessionWork,
}

/// The reasons for queue rejection should be presented in a structured format. The Root should be able to provide actionable information without revealing any errors in the internal implementation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SessionQueueError {
    SessionUnavailable,
    QueueFull,
    BroadcastInactive,
    BroadcastInputNotSupported,
}

/// Only explicit terminal keyboard/text/paste input may be broadcast; focus reports and mouse
/// tracking describe one pane's interaction state and must remain bound to their original owner.
pub(super) fn is_broadcastable_input(event: &TerminalInputEvent) -> bool {
    matches!(
        event,
        TerminalInputEvent::Key(_)
            | TerminalInputEvent::KeyWithText { .. }
            | TerminalInputEvent::Text(_)
            | TerminalInputEvent::Paste(_)
    )
}

/// This function allows for accurate counting of operations that are still being processed, thereby preventing errors such as “emptied” notifications.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct QueueDropSummary {
    pub commands: usize,
    pub input_events: usize,
    pub input_bytes: usize,
    pub broadcast_events: usize,
    /// Read-only historical data items that have been removed from the FIFO. In-flight operations are not counted towards this total.
    pub history_resize_commands: usize,
}

impl QueueDropSummary {
    /// Summarize the number of regular tasks that have been actually removed. Also, record any historical changes in size for use during the retirement process, to reset the status of pending tasks.
    fn include(&mut self, work: &SessionWork) {
        self.commands = self.commands.saturating_add(1);
        match work {
            SessionWork::Input { event, origin } => {
                self.input_events = self.input_events.saturating_add(1);
                self.input_bytes = self.input_bytes.saturating_add(input_size(event));
                if matches!(origin, InputOrigin::Broadcast(_)) {
                    self.broadcast_events = self.broadcast_events.saturating_add(1);
                }
            }
            SessionWork::UiInput(work) => {
                self.input_events = self.input_events.saturating_add(1);
                self.input_bytes = self
                    .input_bytes
                    .saturating_add(input_size(&work.request.event));
                if matches!(work.origin, InputOrigin::Broadcast(_)) {
                    self.broadcast_events = self.broadcast_events.saturating_add(1);
                }
            }
            SessionWork::WheelInputBatch(batch) => {
                self.input_events = self.input_events.saturating_add(batch.events.len());
                self.input_bytes = self
                    .input_bytes
                    .saturating_add(batch.events.iter().map(input_size).sum::<usize>());
            }
            SessionWork::HistoryResize { .. } => {
                self.history_resize_commands = self.history_resize_commands.saturating_add(1);
            }
            SessionWork::Scroll { .. }
            | SessionWork::ScrollTo { .. }
            | SessionWork::SelectionScroll { .. }
            | SessionWork::Resize { .. } => {}
        }
    }

    /// Summarize the undo results of another session, so that the UI prompts for Stop/Close can accurately reflect global changes.
    pub fn merge(&mut self, other: Self) {
        self.commands = self.commands.saturating_add(other.commands);
        self.input_events = self.input_events.saturating_add(other.input_events);
        self.input_bytes = self.input_bytes.saturating_add(other.input_bytes);
        self.broadcast_events = self.broadcast_events.saturating_add(other.broadcast_events);
        self.history_resize_commands = self
            .history_resize_commands
            .saturating_add(other.history_resize_commands);
    }
}

/// Each SessionId has an independent FIFO; the Root only starts a limited number of different session tasks at a time.
pub(super) struct SessionCommandQueues {
    limits: SessionQueueLimits,
    lanes: HashMap<SessionId, SessionLane>,
    ready: VecDeque<SessionId>,
    ready_set: HashSet<SessionId>,
    in_flight: HashSet<SessionId>,
    queued_commands: usize,
    queued_input_bytes: usize,
    broadcast_generation: u64,
    pending_broadcast_generation: Option<u64>,
    active_broadcast: Option<ActiveBroadcast>,
}

struct SessionLane {
    pending: VecDeque<SessionWork>,
    scheduled: bool,
    in_flight: bool,
    in_flight_history_resize_size: Option<TerminalSize>,
    plain_text_dispatch: Option<(Arc<PlainTextDispatch>, usize)>,
}

struct ActiveBroadcast {
    generation: u64,
    targets: Vec<UiSessionBinding>,
}

impl Default for SessionCommandQueues {
    /// Create a separate session queue scheduler; The Root still retains control over the UI lifecycle and service invocation results.
    fn default() -> Self {
        Self::with_limits(SessionQueueLimits::default())
    }
}

impl SessionCommandQueues {
    /// A limited budget can be allocated for testing purposes. It’s possible to verify the behavior under full load, concurrent execution conditions, as well as the semantics of various commands.
    pub fn with_limits(limits: SessionQueueLimits) -> Self {
        Self {
            limits: SessionQueueLimits {
                per_session_commands: limits.per_session_commands.max(1),
                total_commands: limits.total_commands.max(1),
                total_input_bytes: limits.total_input_bytes.max(1),
                concurrent_sessions: limits.concurrent_sessions.max(1),
            },
            lanes: HashMap::new(),
            ready: VecDeque::new(),
            ready_set: HashSet::new(),
            in_flight: HashSet::new(),
            queued_commands: 0,
            queued_input_bytes: 0,
            broadcast_generation: 0,
            pending_broadcast_generation: None,
            active_broadcast: None,
        }
    }

    /// Direct inputs and scroll/resize operations are placed in the corresponding session FIFO. Rejected inputs will not be overwritten by accepted ones.
    pub fn enqueue(
        &mut self,
        session_id: SessionId,
        work: SessionWork,
    ) -> Result<(), SessionQueueError> {
        self.enqueue_with_origin(session_id, work)
    }

    /// Only Direct wheel inputs that have been standardized after admission are accepted. Only when there are consecutive similar events will they be batch-processed. The protocol semantics and byte budget are retained for each individual event.
    ///
    /// @author kongweiguang
    pub fn enqueue_wheel_input(
        &mut self,
        session_id: SessionId,
        work: UiInputWork,
    ) -> Result<(), SessionQueueError> {
        let request = work.request;
        let event = request.event;
        if !work.wheel_input
            || work.origin != InputOrigin::Direct
            || request.binding.session_id != session_id
            || request.expected_context.is_some()
            || request.projection != UiInputProjection::Invalidates
            || work.acceptance.is_some()
            || work.command_line_ticket.is_some()
            || !is_wheel_input(&event)
        {
            return Err(SessionQueueError::SessionUnavailable);
        }
        let event_bytes = input_size(&event);
        let lane = self
            .lanes
            .entry(session_id.clone())
            .or_insert_with(SessionLane::new);
        if let Some(SessionWork::WheelInputBatch(batch)) = lane.pending.back_mut()
            && batch.binding == request.binding
            && wheel_events_are_compatible(batch.events.last(), &event)
            && batch.events.len() < MAX_WHEEL_BATCH_EVENTS
            && batch_input_size(&batch.events).saturating_add(event_bytes) <= MAX_WHEEL_BATCH_BYTES
        {
            if self.queued_input_bytes.saturating_add(event_bytes) > self.limits.total_input_bytes {
                return Err(SessionQueueError::QueueFull);
            }
            batch.events.push(event);
            self.queued_input_bytes = self.queued_input_bytes.saturating_add(event_bytes);
            return Ok(());
        }
        if lane.pending.len() >= self.limits.per_session_commands
            || self.queued_commands >= self.limits.total_commands
            || self.queued_input_bytes.saturating_add(event_bytes) > self.limits.total_input_bytes
        {
            if lane.pending.is_empty() && !lane.in_flight {
                self.lanes.remove(&session_id);
            }
            return Err(SessionQueueError::QueueFull);
        }
        lane.pending
            .push_back(SessionWork::WheelInputBatch(WheelInputBatch {
                binding: request.binding,
                events: vec![event],
            }));
        self.queued_commands = self.queued_commands.saturating_add(1);
        self.queued_input_bytes = self.queued_input_bytes.saturating_add(event_bytes);
        self.schedule_if_ready(&session_id);
        Ok(())
    }

    /// Any subsequent CAS events that are part of the plan must be scheduled before the currently pending regular inputs. These events still need to adhere to the same FIFO budget constraints.
    pub fn enqueue_front(
        &mut self,
        session_id: SessionId,
        work: SessionWork,
    ) -> Result<(), SessionQueueError> {
        let lane = self
            .lanes
            .entry(session_id.clone())
            .or_insert_with(SessionLane::new);
        let input_bytes = work_input_size(&work);
        if lane.pending.len() >= self.limits.per_session_commands
            || self.queued_commands >= self.limits.total_commands
            || self.queued_input_bytes.saturating_add(input_bytes) > self.limits.total_input_bytes
        {
            if lane.pending.is_empty() && !lane.in_flight {
                self.lanes.remove(&session_id);
            }
            return Err(SessionQueueError::QueueFull);
        }
        lane.pending.push_front(work);
        self.queued_commands = self.queued_commands.saturating_add(1);
        self.queued_input_bytes = self.queued_input_bytes.saturating_add(input_bytes);
        self.schedule_if_ready(&session_id);
        Ok(())
    }

    /// The menu processing starts only when the target FIFO is empty, to prevent expired candidates from overwriting already queued user inputs.
    pub fn is_idle(&self, session_id: &SessionId) -> bool {
        self.lanes
            .get(session_id)
            .is_none_or(|lane| !lane.in_flight && lane.pending.is_empty())
    }

    /// The current ACK still occupies a lane. Therefore, only the edited inputs that are waiting in the back end are checked. Dimensions and read-only operations will not prevent the execution of the latest queries.
    pub fn has_pending_edit_input(&self, session_id: &SessionId) -> bool {
        self.lanes.get(session_id).is_some_and(|lane| {
            lane.pending.iter().any(|work| match work {
                SessionWork::Input { event, .. } => input_can_change_editing(event),
                SessionWork::UiInput(work) => input_can_change_editing(&work.request.event),
                SessionWork::WheelInputBatch(_) => true,
                SessionWork::Scroll { .. }
                | SessionWork::ScrollTo { .. }
                | SessionWork::SelectionScroll { .. }
                | SessionWork::Resize { .. }
                | SessionWork::HistoryResize { .. } => false,
            })
        })
    }

    /// Add the same input to each session FIFO using a fixed binding atom. Ensure that each target is assigned only one working box at a time.
    ///
    /// @author kongweiguang
    pub fn enqueue_broadcast_event(
        &mut self,
        generation: u64,
        event: TerminalInputEvent,
    ) -> Result<usize, SessionQueueError> {
        if !is_broadcastable_input(&event) {
            return Err(SessionQueueError::BroadcastInputNotSupported);
        }
        let Some(active) = self.active_broadcast.as_ref() else {
            return Err(SessionQueueError::BroadcastInactive);
        };
        if active.generation != generation {
            return Err(SessionQueueError::BroadcastInactive);
        }
        let targets = active.targets.clone();
        if targets.is_empty() {
            return Err(SessionQueueError::BroadcastInactive);
        }

        let event_bytes = input_size(&event);
        let additional_bytes = event_bytes.saturating_mul(targets.len());
        if self.queued_commands.saturating_add(targets.len()) > self.limits.total_commands
            || self.queued_input_bytes.saturating_add(additional_bytes)
                > self.limits.total_input_bytes
            || targets.iter().any(|binding| {
                self.lanes
                    .get(&binding.session_id)
                    .is_some_and(|lane| lane.pending.len() >= self.limits.per_session_commands)
            })
        {
            return Err(SessionQueueError::QueueFull);
        }

        for binding in &targets {
            let session_id = &binding.session_id;
            let lane = self
                .lanes
                .entry(session_id.clone())
                .or_insert_with(SessionLane::new);
            let mut work = UiInputWork::new(
                UiTerminalInputRequest {
                    binding: binding.clone(),
                    expected_context: None,
                    projection: UiInputProjection::Invalidates,
                    event: event.clone(),
                },
                None,
            );
            work.origin = InputOrigin::Broadcast(generation);
            lane.pending.push_back(SessionWork::UiInput(Box::new(work)));
            self.queued_commands = self.queued_commands.saturating_add(1);
            self.queued_input_bytes = self.queued_input_bytes.saturating_add(event_bytes);
            self.schedule_if_ready(session_id);
        }
        Ok(targets.len())
    }

    /// Create a monotonically increasing token for connection verification purposes. This new Start operation will also render the old verification receipts and broadcast inputs ineffective.
    pub fn begin_broadcast_start(&mut self) -> (u64, QueueDropSummary) {
        self.broadcast_generation = self.broadcast_generation.wrapping_add(1);
        let generation = self.broadcast_generation;
        self.pending_broadcast_generation = Some(generation);
        self.active_broadcast = None;
        let dropped = self.remove_broadcast_work();
        (generation, dropped)
    }

    /// Only the current token can have session-based UI bindings enabled; agents, duplicate sessions, and delayed receipts remain disabled.
    pub fn activate_broadcast(&mut self, generation: u64, targets: Vec<UiSessionBinding>) -> bool {
        if self.pending_broadcast_generation != Some(generation)
            || self.broadcast_generation != generation
            || targets.is_empty()
        {
            return false;
        }
        let mut session_ids = HashSet::with_capacity(targets.len());
        if targets.iter().any(|target| {
            !matches!(target.owner, SessionOwner::Ui { .. })
                || !session_ids.insert(target.session_id.clone())
        }) {
            return false;
        }
        self.pending_broadcast_generation = None;
        self.active_broadcast = Some(ActiveBroadcast {
            generation,
            targets,
        });
        true
    }

    /// Before asynchronous target verification, ensure that the token is still valid. Changing the status to “Stop/Cancel” or restarting the process will cause the token to become invalid.
    pub fn broadcast_start_is_current(&self, generation: u64) -> bool {
        self.pending_broadcast_generation == Some(generation)
            && self.broadcast_generation == generation
    }

    /// Stop broadcasting and cancel any unsent broadcast inputs. Once the one-write operation is completed, any subsequent actions can be terminated.
    pub fn stop_broadcast(&mut self) -> QueueDropSummary {
        self.broadcast_generation = self.broadcast_generation.wrapping_add(1);
        self.pending_broadcast_generation = None;
        self.active_broadcast = None;
        self.remove_broadcast_work()
    }

    /// Only the input, scroll, and size items that have not been sent are canceled. In-flight false
    /// alarms that cannot be canceled will not be marked as canceled. The number of historical
    /// resizes is returned separately, allowing the cleanup process to remove canceled targets
    /// while retaining ongoing targets. Idle lanes can be released, and historical viewports can
    /// still be re-enqueued with precise read-only bindings.
    pub fn cancel_pending(&mut self, session_id: &SessionId) -> QueueDropSummary {
        let mut dropped = QueueDropSummary::default();
        let in_flight = if let Some(lane) = self.lanes.get_mut(session_id) {
            while let Some(work) = lane.pending.pop_front() {
                dropped.include(&work);
                self.queued_commands = self.queued_commands.saturating_sub(1);
                self.queued_input_bytes = self
                    .queued_input_bytes
                    .saturating_sub(work_input_size(&work));
            }
            lane.scheduled = false;
            if let Some((dispatch, count)) = &lane.plain_text_dispatch {
                let unsent = count.saturating_sub(dispatch.stop());
                dropped.commands += unsent;
                dropped.input_events += unsent;
                dropped.input_bytes += unsent; // Each admission is limited to one ASCII byte.
            }
            lane.in_flight
        } else {
            return dropped;
        };
        self.ready_set.remove(session_id);
        self.ready.retain(|candidate| candidate != session_id);
        if !in_flight {
            self.lanes.remove(session_id);
        }
        dropped
    }

    /// Read the actual in-transit historical grid targets, so that they can be retained after the queue is canceled, with their pending completion markers.
    ///
    /// @author kongweiguang
    pub fn in_flight_history_resize_size(&self, session_id: &SessionId) -> Option<TerminalSize> {
        self.lanes
            .get(session_id)
            .and_then(|lane| lane.in_flight_history_resize_size)
    }

    /// Fairly retrieve a ready session task, with each session running independently and the total concurrency not exceeding the fixed budget.
    pub fn take_ready(&mut self) -> Option<ReadySessionWork> {
        if self.in_flight.len() >= self.limits.concurrent_sessions {
            return None;
        }
        while let Some(session_id) = self.ready.pop_front() {
            self.ready_set.remove(&session_id);
            let Some(lane) = self.lanes.get_mut(&session_id) else {
                continue;
            };
            lane.scheduled = false;
            if lane.in_flight {
                continue;
            }
            let Some(work) = lane.pending.pop_front() else {
                continue;
            };
            self.queued_commands = self.queued_commands.saturating_sub(1);
            self.queued_input_bytes = self
                .queued_input_bytes
                .saturating_sub(work_input_size(&work));
            lane.in_flight = true;
            lane.in_flight_history_resize_size = match &work {
                SessionWork::HistoryResize { size, .. } => Some(*size),
                _ => None,
            };
            self.in_flight.insert(session_id.clone());
            return Some(ReadySessionWork { session_id, work });
        }
        None
    }

    /// Only the contiguous ordinary text that is already bound to the current item in transit will
    /// be retained. Any already occupied concurrency slots will be reused. If there is no backlog,
    /// a single-character fast path will be used instead. After leaving the queue, continuous batch
    /// storage is utilized to avoid further maintenance of independent heap allocations for queue
    /// elements.
    ///
    /// @author kongweiguang
    pub(super) fn take_plain_text_following(
        &mut self,
        first: &UiInputWork,
    ) -> Option<PlainTextBatch> {
        if !first.is_batchable_plain_text() {
            return None;
        }
        let lane = self.lanes.get_mut(&first.request.binding.session_id)?;
        if !lane.in_flight || lane.plain_text_dispatch.is_some() {
            return None;
        }
        let mut following = Vec::new();
        while following.len() < MAX_PLAIN_TEXT_BATCH - 1 {
            let Some(SessionWork::UiInput(next)) = lane.pending.front() else {
                break;
            };
            if next.request.binding != first.request.binding || !next.is_batchable_plain_text() {
                break;
            }
            if let Some(SessionWork::UiInput(next)) = lane.pending.pop_front() {
                following.push(*next);
            }
        }
        if following.is_empty() {
            return None;
        }
        self.queued_commands -= following.len();
        self.queued_input_bytes -= following.len();
        let dispatch = Arc::new(PlainTextDispatch::default());
        lane.plain_text_dispatch = Some((Arc::clone(&dispatch), following.len() + 1));
        Some(PlainTextBatch {
            dispatch,
            following,
        })
    }

    /// The processed work result will be scheduled to the next item in the FIFO; the old cancel status of the batch will not be allowed to proceed to the next item.
    ///
    /// @author kongweiguang
    pub fn complete(&mut self, session_id: &SessionId) -> bool {
        if !self.in_flight.remove(session_id) {
            return false;
        }
        let Some(lane_is_empty) = self.lanes.get_mut(session_id).map(|lane| {
            lane.in_flight = false;
            lane.in_flight_history_resize_size = None;
            lane.plain_text_dispatch = None;
            lane.pending.is_empty()
        }) else {
            return true;
        };
        if lane_is_empty {
            self.lanes.remove(session_id);
            self.ready_set.remove(session_id);
            self.ready.retain(|candidate| candidate != session_id);
        } else {
            self.schedule_if_ready(session_id);
        }
        true
    }

    /// Only items related to the specified “generation” are cleared for transmission. Other inputs remain in their original order.
    fn remove_broadcast_work(&mut self) -> QueueDropSummary {
        let mut dropped = QueueDropSummary::default();
        let ids = self.lanes.keys().cloned().collect::<Vec<_>>();
        let mut empty_lanes = Vec::new();
        for session_id in ids {
            let Some((has_ready_work, is_empty)) = self.lanes.get_mut(&session_id).map(|lane| {
                let mut retained = VecDeque::with_capacity(lane.pending.len());
                while let Some(work) = lane.pending.pop_front() {
                    let is_broadcast = match &work {
                        SessionWork::Input { origin, .. } => {
                            matches!(origin, InputOrigin::Broadcast(_))
                        }
                        SessionWork::UiInput(input) => {
                            matches!(input.origin, InputOrigin::Broadcast(_))
                        }
                        SessionWork::WheelInputBatch(_) => false,
                        SessionWork::Scroll { .. }
                        | SessionWork::ScrollTo { .. }
                        | SessionWork::SelectionScroll { .. }
                        | SessionWork::Resize { .. }
                        | SessionWork::HistoryResize { .. } => false,
                    };
                    if is_broadcast {
                        dropped.include(&work);
                        self.queued_commands = self.queued_commands.saturating_sub(1);
                        self.queued_input_bytes = self
                            .queued_input_bytes
                            .saturating_sub(work_input_size(&work));
                    } else {
                        retained.push_back(work);
                    }
                }
                lane.pending = retained;
                (
                    !lane.pending.is_empty(),
                    lane.pending.is_empty() && !lane.in_flight,
                )
            }) else {
                continue;
            };
            if has_ready_work {
                self.schedule_if_ready(&session_id);
            } else if is_empty {
                empty_lanes.push(session_id);
            }
        }
        for session_id in empty_lanes {
            self.lanes.remove(&session_id);
            self.ready_set.remove(&session_id);
            self.ready.retain(|candidate| candidate != &session_id);
        }
        dropped
    }

    /// After checking the source, the items are accepted into the queue, and any adjacent scrolling/size updates are merged in a orderly manner.
    fn enqueue_with_origin(
        &mut self,
        session_id: SessionId,
        work: SessionWork,
    ) -> Result<(), SessionQueueError> {
        let lane = self
            .lanes
            .entry(session_id.clone())
            .or_insert_with(SessionLane::new);
        if let Some(previous) = lane.pending.back_mut() {
            match (&mut *previous, &work) {
                (
                    SessionWork::Scroll { binding, lines },
                    SessionWork::Scroll {
                        binding: next_binding,
                        lines: next,
                    },
                ) if *binding == *next_binding => {
                    *lines = lines.saturating_add(*next);
                    return Ok(());
                }
                (
                    SessionWork::ScrollTo { binding, offset },
                    SessionWork::ScrollTo {
                        binding: next_binding,
                        offset: next,
                    },
                ) if *binding == *next_binding => {
                    // In adjacent absolute positioning, only the most recent target is retained. Any changes to the binding still need to be handled as separate FIFO operations.
                    *offset = *next;
                    return Ok(());
                }
                (
                    SessionWork::SelectionScroll {
                        binding,
                        offset,
                        gesture_id,
                        request_id,
                    },
                    SessionWork::SelectionScroll {
                        binding: next_binding,
                        offset: next_offset,
                        gesture_id: next_gesture_id,
                        request_id: next_request_id,
                    },
                ) if *binding == *next_binding && *gesture_id == *next_gesture_id => {
                    // For the edge scrolling of the same gesture, only the latest target and request number are retained. Old requests will not receive false ACKs.
                    *offset = *next_offset;
                    *request_id = *next_request_id;
                    return Ok(());
                }
                (
                    SessionWork::Resize { binding, size },
                    SessionWork::Resize {
                        binding: next_binding,
                        size: next,
                    },
                ) if *binding == *next_binding => {
                    *size = *next;
                    return Ok(());
                }
                (
                    SessionWork::HistoryResize { binding, size },
                    SessionWork::HistoryResize {
                        binding: next_binding,
                        size: next,
                    },
                ) if *binding == *next_binding => {
                    *size = *next;
                    return Ok(());
                }
                _ => {}
            }
        }
        let input_bytes = work_input_size(&work);
        if lane.pending.len() >= self.limits.per_session_commands
            || self.queued_commands >= self.limits.total_commands
            || self.queued_input_bytes.saturating_add(input_bytes) > self.limits.total_input_bytes
        {
            if lane.pending.is_empty() && !lane.in_flight {
                self.lanes.remove(&session_id);
            }
            return Err(SessionQueueError::QueueFull);
        }
        lane.pending.push_back(work);
        self.queued_commands = self.queued_commands.saturating_add(1);
        self.queued_input_bytes = self.queued_input_bytes.saturating_add(input_bytes);
        self.schedule_if_ready(&session_id);
        Ok(())
    }

    /// The Ready queue prevents the same session from being registered multiple times, ensuring fair rotation and preventing the queue from growing uncontrollably.
    fn schedule_if_ready(&mut self, session_id: &SessionId) {
        let Some(lane) = self.lanes.get_mut(session_id) else {
            return;
        };
        if !lane.in_flight && !lane.scheduled && !lane.pending.is_empty() {
            lane.scheduled = true;
            self.ready_set.insert(session_id.clone());
            self.ready.push_back(session_id.clone());
        }
    }
}

impl SessionLane {
    /// Create an empty session FIFO; the shutdown status is controlled by the workspace runtime.
    fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            scheduled: false,
            in_flight: false,
            in_flight_history_resize_size: None,
            plain_text_dispatch: None,
        }
    }
}

/// Estimate the upper bound cost of an event in the queue. Fixed values are used for ordinary control keys, while text is charged based on the number of UTF-8 bytes.
fn input_size(event: &TerminalInputEvent) -> usize {
    match event {
        TerminalInputEvent::Text(text) | TerminalInputEvent::Paste(text) => text.len(),
        TerminalInputEvent::KeyWithText { text, .. } => text.len().saturating_add(32),
        TerminalInputEvent::Key(_)
        | TerminalInputEvent::Mouse(_)
        | TerminalInputEvent::Wheel { .. }
        | TerminalInputEvent::Focus(_) => 32,
    }
}

/// The roller-based batch processing mechanism only accepts scrolling reports and unmodified direction key inputs. This prevents false counts of repeated steps due to incorrect interpretation of actual keyboard inputs.
///
/// @author kongweiguang
fn is_wheel_input(event: &TerminalInputEvent) -> bool {
    match event {
        TerminalInputEvent::Wheel { event, .. } => match event {
            kerminal_terminal::input::WheelInput::Mouse(mouse) => {
                mouse.action == kerminal_terminal::input::TerminalMouseAction::Scroll
                    && matches!(
                        mouse.button,
                        kerminal_terminal::input::TerminalMouseButton::WheelUp
                            | kerminal_terminal::input::TerminalMouseButton::WheelDown
                            | kerminal_terminal::input::TerminalMouseButton::WheelLeft
                            | kerminal_terminal::input::TerminalMouseButton::WheelRight
                    )
            }
            kerminal_terminal::input::WheelInput::Alternate(key) => matches!(
                key,
                kerminal_terminal::input::TerminalKey::Up
                    | kerminal_terminal::input::TerminalKey::Down
            ),
        },
        TerminalInputEvent::Mouse(_)
        | TerminalInputEvent::Key(_)
        | TerminalInputEvent::KeyWithText { .. }
        | TerminalInputEvent::Text(_)
        | TerminalInputEvent::Paste(_)
        | TerminalInputEvent::Focus(_) => false,
    }
}

/// Only adjacent wheel inputs belonging to the same protocol category share a single queue batch. The specific coordinates and directions remain unchanged, following the original order.
///
/// @author kongweiguang
fn wheel_events_are_compatible(
    previous: Option<&TerminalInputEvent>,
    next: &TerminalInputEvent,
) -> bool {
    matches!(
        (previous, next),
        (
            Some(TerminalInputEvent::Wheel {
                event: kerminal_terminal::input::WheelInput::Mouse(_),
                ..
            }),
            TerminalInputEvent::Wheel {
                event: kerminal_terminal::input::WheelInput::Mouse(_),
                ..
            }
        ) | (
            Some(TerminalInputEvent::Wheel {
                event: kerminal_terminal::input::WheelInput::Alternate(_),
                ..
            }),
            TerminalInputEvent::Wheel {
                event: kerminal_terminal::input::WheelInput::Alternate(_),
                ..
            }
        )
    )
}

/// Returns the budgeted cost for the entire protocol description in the batch. The number of compressed queue items is not used to represent the actual number of bytes involved in the event.
///
/// @author kongweiguang
fn batch_input_size(events: &[TerminalInputEvent]) -> usize {
    events.iter().map(input_size).sum()
}

/// Only the number of bytes generated by input events is counted. Scrolling and resizing are limited by the budget allocated to related commands.
fn work_input_size(work: &SessionWork) -> usize {
    match work {
        SessionWork::Input { event, .. } => input_size(event),
        SessionWork::UiInput(work) => input_size(&work.request.event),
        SessionWork::WheelInputBatch(batch) => batch_input_size(&batch.events),
        SessionWork::Scroll { .. }
        | SessionWork::ScrollTo { .. }
        | SessionWork::SelectionScroll { .. }
        | SessionWork::Resize { .. }
        | SessionWork::HistoryResize { .. } => 0,
    }
}

/// The snapshot receipts for each generation only include the request generation and revision numbers. The viewport position is exclusively controlled by the terminal engine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SnapshotRequestToken {
    generation: u64,
}

/// One pane corresponds to one tracker. Explicit viewport operations will invalidate the old generation. Snapshot requests only read the current viewport of the engine.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct SnapshotRequestGate {
    generation: u64,
    accepted_revision: Option<u64>,
}

impl SnapshotRequestGate {
    /// A request to establish a read-only view of the current engine. The “revision” parameter represents the unique incremental baseline for reading data; this value cannot be updated via the UI to maintain the scrolling state.
    ///
    /// @author kongweiguang
    pub fn begin(
        &mut self,
    ) -> (
        SnapshotRequestToken,
        kerminal_terminal::snapshot::RenderSnapshotRequest,
    ) {
        self.generation = self.generation.wrapping_add(1);
        let token = SnapshotRequestToken {
            generation: self.generation,
        };
        (
            token,
            kerminal_terminal::snapshot::RenderSnapshotRequest {
                since_revision: self.accepted_revision,
            },
        )
    }

    /// Accept the snapshot of the latest generation with no revision fallback; the SessionId will be verified separately by the runtime that holds the pane.
    ///
    /// @author kongweiguang
    pub fn accept(&mut self, token: SnapshotRequestToken, revision: u64) -> bool {
        if token.generation != self.generation
            || self
                .accepted_revision
                .is_some_and(|current| revision < current)
        {
            return false;
        }
        self.accepted_revision = Some(revision);
        true
    }

    /// When the pane is switched off or a session is closed, all unfinished receipts become invalid, but the last visible snapshot remains unchanged.
    pub fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// When switching between sessions, it is necessary to revoke the incremental baseline to prevent the new engine from having its smaller revisions permanently rejected by the old session snapshot.
    ///
    /// @author kongweiguang
    pub fn reset_for_session_change(&mut self) {
        self.invalidate();
        self.accepted_revision = None;
    }

    /// The invalidation of the viewport and size settings only affects those pending acknowledgments. Whether the first frame of this generation has been confirmed or not remains independent of these normal rendering changes.
    ///
    /// @author kongweiguang
    pub fn has_accepted_snapshot(&self) -> bool {
        self.accepted_revision.is_some()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_session_queue.rs"]
mod tests;

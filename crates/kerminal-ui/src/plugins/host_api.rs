//! Bounded async handoff for plugin host requests; neither the window thread nor callers wait on OS threads.
//!
//! @author kongweiguang

use std::{
    collections::{BTreeMap, VecDeque},
    future::{Future, poll_fn},
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
};

/// Bounded handoff failures explicitly distinguish overload, shutdown and internal synchronization errors, so callers can map them to protocol errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PluginUiQueueError {
    Full,
    Closed,
    Poisoned,
    InvalidCapacity,
    MissingRoute,
    DuplicateRoute,
}

struct QueueState<M, R> {
    requests: VecDeque<PluginUiRequest<M, R>>,
    completions: Vec<Weak<Completion<R>>>,
    receiver_waker: Option<Waker>,
    senders_alive: bool,
    receiver_open: bool,
}

struct Queue<M, R> {
    capacity: usize,
    state: Mutex<QueueState<M, R>>,
}

struct SenderLifetime<M, R> {
    queue: Weak<Queue<M, R>>,
}

/// The background holds senders; after the last sender is released, the window can still consume accepted requests.
pub(crate) struct PluginUiSender<M, R> {
    queue: Arc<Queue<M, R>>,
    lifetime: Arc<SenderLifetime<M, R>>,
}

/// A single window driver exclusively owns the receiver, avoiding competing consumption of the same request by multiple windows.
pub(crate) struct PluginUiReceiver<M, R> {
    queue: Arc<Queue<M, R>>,
}

struct CompletionState<R> {
    reply: Option<R>,
    finished: bool,
    caller_alive: bool,
    reply_waker: Option<Waker>,
    cancelled_waker: Option<Waker>,
}

struct Completion<R> {
    state: Mutex<CompletionState<R>>,
    registration: Option<Arc<Mutex<bool>>>,
    retired: AtomicBool,
}

/// Each request allows exactly one reply; before executing side effects the window must additionally verify instance and target binding.
pub(crate) struct PluginUiRequest<M, R> {
    message: Option<M>,
    completion: Option<Arc<Completion<R>>>,
}

/// The caller waits for the single reply; abandoning the wait notifies the window, which must stop uncommitted operations.
pub(crate) struct PluginUiResponse<R> {
    completion: Arc<Completion<R>>,
}

/// A queue's senders and its sole receiver must be created as a pair, avoiding cross-queue mismatching.
type PluginUiChannel<M, R> = (PluginUiSender<M, R>, PluginUiReceiver<M, R>);

/// Capacity limits both queued requests and those handed to the window but not yet completed, preventing slow popups from bypassing the cap.
pub(crate) fn plugin_ui_queue<M, R>(
    capacity: usize,
) -> Result<PluginUiChannel<M, R>, PluginUiQueueError> {
    if capacity == 0 {
        return Err(PluginUiQueueError::InvalidCapacity);
    }
    let queue = Arc::new(Queue {
        capacity,
        state: Mutex::new(QueueState {
            requests: VecDeque::new(),
            completions: Vec::new(),
            receiver_waker: None,
            senders_alive: true,
            receiver_open: true,
        }),
    });
    let sender = PluginUiSender {
        lifetime: Arc::new(SenderLifetime {
            queue: Arc::downgrade(&queue),
        }),
        queue: Arc::clone(&queue),
    };
    Ok((sender, PluginUiReceiver { queue }))
}

impl<M, R> Clone for PluginUiSender<M, R> {
    /// Cloning only shares one sender lifetime; the receive loop ends only when the last clone is released.
    fn clone(&self) -> Self {
        Self {
            queue: Arc::clone(&self.queue),
            lifetime: Arc::clone(&self.lifetime),
        }
    }
}

impl<M, R> PluginUiSender<M, R> {
    /// Enqueueing never waits for the window; returns immediately when full, avoiding unbounded memory buildup in background tasks.
    pub(crate) fn try_send(&self, message: M) -> Result<PluginUiResponse<R>, PluginUiQueueError> {
        let (response, receiver_waker) = self.enqueue(message, None)?;
        if let Some(waker) = receiver_waker {
            waker.wake();
        }
        Ok(response)
    }

    /// Binds the instance gate before enqueueing and wakes the window after releasing the lock, avoiding stale requests between close and re-registration.
    fn enqueue(
        &self,
        message: M,
        registration: Option<Arc<Mutex<bool>>>,
    ) -> Result<(PluginUiResponse<R>, Option<Waker>), PluginUiQueueError> {
        let mut state = self
            .queue
            .state
            .lock()
            .map_err(|_| PluginUiQueueError::Poisoned)?;
        if !state.receiver_open {
            return Err(PluginUiQueueError::Closed);
        }
        state.completions.retain(|completion| {
            completion
                .upgrade()
                .is_some_and(|completion| !completion.retired.load(Ordering::Acquire))
        });
        if state.completions.len() >= self.queue.capacity
            || state.requests.len() >= self.queue.capacity
        {
            return Err(PluginUiQueueError::Full);
        }
        let completion = Arc::new(Completion {
            state: Mutex::new(CompletionState {
                reply: None,
                finished: false,
                caller_alive: true,
                reply_waker: None,
                cancelled_waker: None,
            }),
            registration,
            retired: AtomicBool::new(false),
        });
        state.completions.push(Arc::downgrade(&completion));
        state.requests.push_back(PluginUiRequest {
            message: Some(message),
            completion: Some(Arc::clone(&completion)),
        });
        Ok((PluginUiResponse { completion }, state.receiver_waker.take()))
    }
}
struct InstanceRoute<M, R> {
    registration: Arc<Mutex<bool>>,
    sender: PluginUiSender<M, R>,
    completions: Vec<Weak<Completion<R>>>,
}

/// Each full instance identity binds exactly one window queue; closing an instance never affects other instances in the same window.
pub(crate) struct PluginUiRoutes<K: Ord, M, R> {
    entries: Arc<Mutex<BTreeMap<K, InstanceRoute<M, R>>>>,
}

/// The window holds the registration handle; closing the original instance cancels its queued and in-flight calls.
pub(crate) struct PluginUiRouteGuard<K: Ord, M, R> {
    key: K,
    registration: Arc<Mutex<bool>>,
    entries: Arc<Mutex<BTreeMap<K, InstanceRoute<M, R>>>>,
    active: bool,
}

impl<K: Ord, M, R> Clone for PluginUiRoutes<K, M, R> {
    /// Callers share the same identity table, so instance closure takes effect immediately for all background holders.
    fn clone(&self) -> Self {
        Self {
            entries: Arc::clone(&self.entries),
        }
    }
}

impl<K: Ord + Clone, M, R> PluginUiRoutes<K, M, R> {
    /// Creates an empty table at startup; views must register with the original window before they can receive host requests.
    pub(crate) fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Duplicate registration of the same identity is refused, preventing a new window from silently hijacking an old instance's requests.
    pub(crate) fn register(
        &self,
        key: K,
        sender: PluginUiSender<M, R>,
    ) -> Result<PluginUiRouteGuard<K, M, R>, PluginUiQueueError> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| PluginUiQueueError::Poisoned)?;
        if entries.contains_key(&key) {
            return Err(PluginUiQueueError::DuplicateRoute);
        }
        let registration = Arc::new(Mutex::new(true));
        entries.insert(
            key.clone(),
            InstanceRoute {
                registration: Arc::clone(&registration),
                sender,
                completions: Vec::new(),
            },
        );
        Ok(PluginUiRouteGuard {
            key,
            registration,
            entries: Arc::clone(&self.entries),
            active: true,
        })
    }

    /// Identity lookup, enqueue and unregistration chain atomically; when the original instance is missing, requests must not be redirected to the current window.
    pub(crate) fn try_send(
        &self,
        key: &K,
        message: M,
    ) -> Result<PluginUiResponse<R>, PluginUiQueueError> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| PluginUiQueueError::Poisoned)?;
        let entry = entries
            .get_mut(key)
            .ok_or(PluginUiQueueError::MissingRoute)?;
        let (response, receiver_waker) = entry
            .sender
            .enqueue(message, Some(Arc::clone(&entry.registration)))?;
        entry.completions.retain(|completion| {
            completion
                .upgrade()
                .is_some_and(|completion| !completion.retired.load(Ordering::Acquire))
        });
        entry.completions.push(Arc::downgrade(&response.completion));
        drop(entries);
        if let Some(waker) = receiver_waker {
            waker.wake();
        }
        Ok(response)
    }
}

impl<K: Ord, M, R> PluginUiRouteGuard<K, M, R> {
    /// Close the submission gate before undoing this registration; wake-up happens outside the lock, avoiding old requests hitting new instances or callback reentry.
    pub(crate) fn close(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let matches = entries
            .get(&self.key)
            .is_some_and(|entry| Arc::ptr_eq(&entry.registration, &self.registration));
        let route = if matches {
            let mut active = self
                .registration
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *active = false;
            entries.remove(&self.key)
        } else {
            None
        };
        drop(entries);
        if let Some(route) = route {
            for completion in route
                .completions
                .into_iter()
                .filter_map(|completion| completion.upgrade())
            {
                completion.close();
            }
        }
    }
}

impl<K: Ord, M, R> Drop for PluginUiRouteGuard<K, M, R> {
    /// Runs the same cleanup when the instance entity is unexpectedly dropped, preventing old requests from continuing to act on new instances.
    fn drop(&mut self) {
        self.close();
    }
}
impl<M, R> Drop for SenderLifetime<M, R> {
    /// During cleanup, even with a poisoned lock only the receiver is woken; never disguise exceptions as successful operations.
    fn drop(&mut self) {
        let Some(queue) = self.queue.upgrade() else {
            return;
        };
        let mut state = queue
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.senders_alive = false;
        let waker = state.receiver_waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<M, R> PluginUiReceiver<M, R> {
    /// Uses the registered Waker to wake the window task: no polling, no blocking the UI thread, no new runtime.
    pub(crate) async fn next(
        &mut self,
    ) -> Result<Option<PluginUiRequest<M, R>>, PluginUiQueueError> {
        poll_fn(|cx| {
            let mut state = match self.queue.state.lock() {
                Ok(state) => state,
                Err(_) => return Poll::Ready(Err(PluginUiQueueError::Poisoned)),
            };
            if let Some(request) = state.requests.pop_front() {
                return Poll::Ready(Ok(Some(request)));
            }
            if !state.receiver_open || !state.senders_alive {
                return Poll::Ready(Ok(None));
            }
            replace_waker(&mut state.receiver_waker, cx.waker());
            Poll::Pending
        })
        .await
    }
}

impl<M, R> Drop for PluginUiReceiver<M, R> {
    /// When the window driver is released, both queued and in-flight requests are woken, preventing callers from waiting forever on a destroyed window.
    fn drop(&mut self) {
        let mut state = self
            .queue
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.receiver_open = false;
        let requests = std::mem::take(&mut state.requests);
        let completions = std::mem::take(&mut state.completions);
        let receiver_waker = state.receiver_waker.take();
        drop(state);
        for completion in completions
            .into_iter()
            .filter_map(|completion| completion.upgrade())
        {
            completion.close();
        }
        drop(requests);
        if let Some(waker) = receiver_waker {
            waker.wake();
        }
    }
}

impl<M, R> PluginUiRequest<M, R> {
    /// The message is handed out only once; the reply handle stays in the request so results can be returned after the popup ends.
    pub(crate) fn take_message(&mut self) -> Option<M> {
        self.message.take()
    }

    /// Commits the short synchronous side effect inside the reply lock, giving caller cancellation and commit results a definite ordering.
    /// The closure must not block, await async work or reenter this queue; popup waits must finish before committing.
    pub(crate) fn complete_with(mut self, action: impl FnOnce() -> R) -> bool {
        let Some(completion) = self.completion.take() else {
            return false;
        };
        let accepted = completion.complete_with(action);
        completion.retired.store(true, Ordering::Release);
        accepted
    }
}

impl<M, R> Drop for PluginUiRequest<M, R> {
    /// Unreplied requests leaving the window terminate explicitly; plugins must never misread interruption as success.
    fn drop(&mut self) {
        if let Some(completion) = self.completion.take() {
            completion.close();
            completion.retired.store(true, Ordering::Release);
        }
    }
}

impl<R> Completion<R> {
    /// Hold the instance gate before acquiring the reply lock; if close or cancellation acquired the gate first, the operation does not execute.
    fn complete_with(&self, action: impl FnOnce() -> R) -> bool {
        let route = match self
            .registration
            .as_ref()
            .map(|registration| registration.lock())
        {
            Some(Ok(active)) if *active => Some(active),
            Some(_) => return false,
            None => None,
        };
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.finished || !state.caller_alive {
            return false;
        }
        state.reply = Some(action());
        state.finished = true;
        let reply_waker = state.reply_waker.take();
        let cancelled_waker = state.cancelled_waker.take();
        drop(state);
        drop(route);
        if let Some(waker) = reply_waker {
            waker.wake();
        }
        if let Some(waker) = cancelled_waker {
            waker.wake();
        }
        true
    }
    /// When the receiver closes or requests are dropped, only uncompleted requests are cleaned up; previously committed replies are preserved.
    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.finished {
            return;
        }
        state.finished = true;
        let reply_waker = state.reply_waker.take();
        let cancelled_waker = state.cancelled_waker.take();
        drop(state);
        if let Some(waker) = reply_waker {
            waker.wake();
        }
        if let Some(waker) = cancelled_waker {
            waker.wake();
        }
    }
}

impl<R> PluginUiResponse<R> {
    /// Cancellation and synchronous commit share the gate; completed results take precedence and must never be reported as cancelled.
    pub(crate) fn cancel_if_pending(&mut self) -> Result<Option<R>, PluginUiQueueError> {
        let mut state = self
            .completion
            .state
            .lock()
            .map_err(|_| PluginUiQueueError::Poisoned)?;
        if let Some(reply) = state.reply.take() {
            return Ok(Some(reply));
        }
        if state.finished {
            return Err(PluginUiQueueError::Closed);
        }
        state.caller_alive = false;
        let cancelled_waker = state.cancelled_waker.take();
        drop(state);
        if let Some(waker) = cancelled_waker {
            waker.wake();
        }
        Ok(None)
    }
}
impl<R> Future for PluginUiResponse<R> {
    type Output = Result<R, PluginUiQueueError>;

    /// The reply value is taken exactly once inside the lock; window close and internal synchronization errors are explicitly passed to the caller.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = match self.completion.state.lock() {
            Ok(state) => state,
            Err(_) => return Poll::Ready(Err(PluginUiQueueError::Poisoned)),
        };
        if let Some(reply) = state.reply.take() {
            return Poll::Ready(Ok(reply));
        }
        if state.finished {
            return Poll::Ready(Err(PluginUiQueueError::Closed));
        }
        replace_waker(&mut state.reply_waker, cx.waker());
        Poll::Pending
    }
}

impl<R> Drop for PluginUiResponse<R> {
    /// Abandoning the wait does not release the in-flight request quota; extra work is accepted only once the window reclaims the request.
    fn drop(&mut self) {
        let mut state = self
            .completion
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.caller_alive = false;
        let waker = state.cancelled_waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// Replace the Waker only when the task identity changes, avoiding wakeups while holding the lock and pointless reference counting.
fn replace_waker(slot: &mut Option<Waker>, waker: &Waker) {
    if slot
        .as_ref()
        .is_none_or(|current| !current.will_wake(waker))
    {
        *slot = Some(waker.clone());
    }
}

#[cfg(test)]
#[path = "../../tests/unit/plugin_host_api.rs"]
mod tests;

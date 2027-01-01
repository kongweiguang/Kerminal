//! A repeatable awaitable result for one open request, shared by the UI acknowledgement and the close flow.
//!
//! @author kongweiguang

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use super::OpenResult;

#[cfg(test)]
#[path = "../../../tests/unit/rdp_pending.rs"]
mod tests;

/// The result completes only once; multiple waiters share the same session handle without triggering a second connection.
#[derive(Clone)]
pub(super) struct PendingOpen(Arc<Mutex<OpenState>>);

enum OpenState {
    Pending(Vec<Waker>),
    Ready(OpenResult),
}

impl PendingOpen {
    /// The initial result is not yet available; the caller is responsible for starting the single open task.
    pub(super) fn new() -> Self {
        Self(Arc::new(Mutex::new(OpenState::Pending(Vec::new()))))
    }

    /// Store the result before waking all observers, so the close flow and the connection acknowledgement do not race and lose late resources.
    pub(super) fn finish(&self, result: OpenResult) {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let previous = std::mem::replace(&mut *state, OpenState::Ready(result));
        drop(state);
        if let OpenState::Pending(waiters) = previous {
            for waiter in waiters {
                waiter.wake();
            }
        }
    }
}

impl Future for PendingOpen {
    type Output = OpenResult;

    /// Registration and result reads are guarded by the same short lock, resolving the race between result completion and waiter registration.

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        match &mut *state {
            OpenState::Ready(result) => Poll::Ready(result.clone()),
            OpenState::Pending(waiters) => {
                if !waiters.iter().any(|waiter| waiter.will_wake(cx.waker())) {
                    waiters.push(cx.waker().clone());
                }
                Poll::Pending
            }
        }
    }
}

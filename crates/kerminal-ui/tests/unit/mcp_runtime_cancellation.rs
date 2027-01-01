//! The MCP runtime UI is waiting for the collaboration from the bridge to cancel the regression.
//!
//! @author kongweiguang

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
};

use tokio_util::sync::CancellationToken;

use crate::features::mcp_runtime::await_operation_with_cooperative_cancellation;

struct CleanupOperation {
    cancellation: CancellationToken,
    cleanup_acknowledged: Arc<AtomicBool>,
    cleanup_started: Arc<AtomicBool>,
    cleanup_completed: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

impl Future for CleanupOperation {
    type Output = &'static str;

    /// After canceling the operation, it is still necessary to wait for the resource owner to confirm the cleanup before returning the result to the UI.
    fn poll(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if !this.cancellation.is_cancelled() {
            return Poll::Pending;
        }

        this.cleanup_started.store(true, Ordering::SeqCst);
        if !this.cleanup_acknowledged.load(Ordering::SeqCst) {
            return Poll::Pending;
        }

        this.cleanup_completed.store(true, Ordering::SeqCst);
        Poll::Ready("cleanup acknowledged")
    }
}

impl Drop for CleanupOperation {
    /// Mark the point in time when the original operation “future” is discarded. Ensure that the cancel operation only signals the change but does not discard the owner prematurely.
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

/// Use a manual poll during non-running periods to cancel the state, avoiding introducing a second Tokio runtime during testing.
fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    let mut context = Context::from_waker(Waker::noop());
    future.poll(&mut context)
}

/// Both the shared verification user cancellation and task cancellation wait for the cleanup acknowledgment of the same operation.
fn assert_cancel_waits_for_cleanup(cancel_user_request: bool) {
    let operation_cancellation = CancellationToken::new();
    let user_cancellation = CancellationToken::new();
    let task_cancellation = CancellationToken::new();
    let cleanup_acknowledged = Arc::new(AtomicBool::new(false));
    let cleanup_started = Arc::new(AtomicBool::new(false));
    let cleanup_completed = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));

    let operation = CleanupOperation {
        cancellation: operation_cancellation.clone(),
        cleanup_acknowledged: Arc::clone(&cleanup_acknowledged),
        cleanup_started: Arc::clone(&cleanup_started),
        cleanup_completed: Arc::clone(&cleanup_completed),
        dropped: Arc::clone(&dropped),
    };
    let mut waiting = Box::pin(await_operation_with_cooperative_cancellation(
        operation,
        operation_cancellation.clone(),
        user_cancellation.clone(),
        task_cancellation.clone(),
    ));

    assert!(matches!(poll_once(waiting.as_mut()), Poll::Pending));
    if cancel_user_request {
        user_cancellation.cancel();
    } else {
        task_cancellation.cancel();
    }
    assert!(matches!(poll_once(waiting.as_mut()), Poll::Pending));
    assert!(operation_cancellation.is_cancelled());
    assert!(matches!(poll_once(waiting.as_mut()), Poll::Pending));
    assert!(cleanup_started.load(Ordering::SeqCst));
    assert!(!cleanup_completed.load(Ordering::SeqCst));
    assert!(!dropped.load(Ordering::SeqCst));

    cleanup_acknowledged.store(true, Ordering::SeqCst);
    assert_eq!(
        poll_once(waiting.as_mut()),
        Poll::Ready("cleanup acknowledged")
    );
    assert!(cleanup_completed.load(Ordering::SeqCst));
    assert!(dropped.load(Ordering::SeqCst));
}

/// When the user cancels, it waits for the actual cleanup to complete before dropping the start future directly.
#[test]
fn user_cancellation_waits_for_cleanup_acknowledgement() {
    assert_cancel_waits_for_cleanup(true);
}

/// When the executor cancels the wait, it also sends a cancellation signal to the operation.
#[test]
fn task_cancellation_waits_for_cleanup_acknowledgement() {
    assert_cancel_waits_for_cleanup(false);
}

/// If the operation has already been completed, the cancellation that can be observed later should not override its actual completion result.
#[test]
fn operation_completion_wins_before_cancellation() {
    let operation_cancellation = CancellationToken::new();
    let user_cancellation = CancellationToken::new();
    let task_cancellation = CancellationToken::new();
    user_cancellation.cancel();

    let mut waiting = Box::pin(await_operation_with_cooperative_cancellation(
        async { "operation completed" },
        operation_cancellation.clone(),
        user_cancellation,
        task_cancellation,
    ));

    assert_eq!(
        poll_once(waiting.as_mut()),
        Poll::Ready("operation completed")
    );
    assert!(!operation_cancellation.is_cancelled());
}

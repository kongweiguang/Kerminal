//! The open receipt can be awaited by both the UI and the close path; completion must not lose wakeups.
//!
//! @author kongweiguang

use super::*;
use kerminal_application::{AppError, PublicErrorCode};
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

struct Counter(AtomicUsize);
impl Wake for Counter {
    /// Every waiter must receive the completion notification rather than depending on another task to keep polling.
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// One open result wakes two independent waiters; an error identity must not be converted into success.
#[test]
fn rdp_pending_open_wakes_each_waiter_and_retains_result() {
    let pending = PendingOpen::new();
    let mut first = pending.clone();
    let mut second = pending.clone();
    let first_count = Arc::new(Counter(AtomicUsize::new(0)));
    let second_count = Arc::new(Counter(AtomicUsize::new(0)));
    let first_waker = Waker::from(first_count.clone());
    let second_waker = Waker::from(second_count.clone());
    assert!(
        Pin::new(&mut first)
            .poll(&mut Context::from_waker(&first_waker))
            .is_pending()
    );
    assert!(
        Pin::new(&mut second)
            .poll(&mut Context::from_waker(&second_waker))
            .is_pending()
    );
    pending.finish(Err(AppError::authentication_failed()));
    assert_eq!(first_count.0.load(Ordering::SeqCst), 1);
    assert_eq!(second_count.0.load(Ordering::SeqCst), 1);
    for mut waiter in [first, second] {
        match Pin::new(&mut waiter).poll(&mut Context::from_waker(&first_waker)) {
            Poll::Ready(Err(error)) => {
                assert_eq!(error.public_code(), PublicErrorCode::AuthenticationFailed)
            }
            _ => panic!("expected the retained authentication error"),
        }
    }
}

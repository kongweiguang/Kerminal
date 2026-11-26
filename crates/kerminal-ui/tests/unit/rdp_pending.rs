//! 打开回执可被界面和关闭路径同时等待，完成时不能丢失唤醒。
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
    /// 每个等待者应收到完成通知，而不依赖另一个任务继续轮询。
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// 同一打开结果唤醒两个独立等待者，错误身份不会被转成成功。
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

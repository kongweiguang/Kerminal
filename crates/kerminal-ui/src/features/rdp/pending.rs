//! 一个打开请求的可重复等待结果，供界面回执和关闭流程共同持有。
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

/// 结果只完成一次；多个等待者共享同一会话句柄，不产生第二次连接。
#[derive(Clone)]
pub(super) struct PendingOpen(Arc<Mutex<OpenState>>);

enum OpenState {
    Pending(Vec<Waker>),
    Ready(OpenResult),
}

impl PendingOpen {
    /// 初始结果尚未可用；调用方负责启动唯一打开任务。
    pub(super) fn new() -> Self {
        Self(Arc::new(Mutex::new(OpenState::Pending(Vec::new()))))
    }

    /// 先保存结果再唤醒所有观察者，避免关闭与连接回执竞争丢失迟到资源。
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

    /// 注册与结果读取由同一短锁保护，解决结果完成和等待注册之间的竞态。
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

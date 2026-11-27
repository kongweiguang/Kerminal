//! 终端宿主信号的有界投递、剪贴板校验与每会话响铃合批。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use kerminal_application::sessions::TerminalHostSignal;
use kerminal_domain::identity::SessionId;
use kerminal_terminal::TerminalHostEvent;
use tokio::{
    sync::{Notify, broadcast},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const MAX_CLIPBOARD_BYTES: usize = 131_072;
const BELL_WINDOW: Duration = Duration::from_millis(250);

/// 一个会话的广播出口与响铃累计器；发送端不等待订阅者或系统通知。
#[derive(Clone)]
pub(super) struct HostSignalPublisher {
    sender: broadcast::Sender<TerminalHostSignal>,
    bell: Arc<BellAccumulator>,
}

#[derive(Default)]
struct BellAccumulator {
    state: Mutex<BellState>,
    changed: Notify,
}

#[derive(Default)]
struct BellState {
    pending: usize,
    next_allowed: Option<Instant>,
}

impl HostSignalPublisher {
    /// 每个会话使用独立累计器，同时共享 manager 的有界广播。
    ///
    /// @author kongweiguang
    pub(super) fn new(sender: broadcast::Sender<TerminalHostSignal>) -> Self {
        Self {
            sender,
            bell: Arc::new(BellAccumulator::default()),
        }
    }

    /// 不等待接收者，满队列由广播通道淘汰最旧信号。
    ///
    /// @author kongweiguang
    pub(super) fn send(&self, signal: TerminalHostSignal) {
        let _ = self.sender.send(signal);
    }

    /// 在测试中观察共享广播，真实调用方通过 SessionService 订阅。
    ///
    /// @author kongweiguang
    #[cfg(test)]
    pub(super) fn subscribe(&self) -> broadcast::Receiver<TerminalHostSignal> {
        self.sender.subscribe()
    }

    /// 限制外部终端向剪贴板注入的大小和控制字符；保留正常文本中的换行和制表符。
    ///
    /// @author kongweiguang
    pub(super) fn publish_output(
        &self,
        session_id: &SessionId,
        events: Vec<TerminalHostEvent>,
        bells: usize,
    ) {
        for event in events {
            match event {
                TerminalHostEvent::ClipboardStore { text, .. } if valid_clipboard(&text) => {
                    self.send(TerminalHostSignal::ClipboardWrite {
                        session_id: session_id.clone(),
                        text,
                    });
                }
                TerminalHostEvent::DesktopNotification { title, body } => {
                    self.send(TerminalHostSignal::DesktopNotification {
                        session_id: session_id.clone(),
                        title,
                        body,
                    });
                }
                _ => {}
            }
        }
        if bells > 0 {
            let mut state = self
                .bell
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.pending = state.pending.saturating_add(bells);
            let now = Instant::now();
            if state.next_allowed.is_none_or(|deadline| now >= deadline) {
                let count = std::mem::take(&mut state.pending);
                state.next_allowed = Some(now + BELL_WINDOW);
                self.send(TerminalHostSignal::Bell {
                    session_id: session_id.clone(),
                    count,
                });
            } else {
                self.bell.changed.notify_one();
            }
        }
    }

    /// 首响同步入队；尾随响铃在冷却到期或关闭收尾时合并，reader 会按调用方截止时间等待任务。
    ///
    /// @author kongweiguang
    pub(super) async fn run_bells(&self, session_id: SessionId, cancellation: CancellationToken) {
        loop {
            let deadline = {
                let state = self
                    .bell
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (state.pending > 0).then_some(state.next_allowed).flatten()
            };
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                _ = self.bell.changed.notified() => {},
                _ = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let mut state = self.bell.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let now = Instant::now();
                    if state.pending > 0 && state.next_allowed.is_some_and(|deadline| now >= deadline) {
                        let count = std::mem::take(&mut state.pending);
                        state.next_allowed = Some(now + BELL_WINDOW);
                        self.send(TerminalHostSignal::Bell { session_id: session_id.clone(), count });
                    }
                }
            }
        }
        // 保留已解析的尾随响铃；等待仍由 reader 的同一绝对 deadline 管辖。
        let deadline = {
            let state = self
                .bell
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (state.pending > 0).then_some(state.next_allowed).flatten()
        };
        if let Some(deadline) = deadline {
            tokio::time::sleep_until(deadline).await;
            let mut state = self
                .bell
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.pending > 0 {
                let count = std::mem::take(&mut state.pending);
                state.next_allowed = Some(Instant::now() + BELL_WINDOW);
                self.send(TerminalHostSignal::Bell { session_id, count });
            }
        }
    }
}

/// OSC 52 是不可信输入；排除 C0、DEL 和 C1 控制字符，避免向剪贴板注入终端控制序列。
///
/// @author kongweiguang
fn valid_clipboard(text: &str) -> bool {
    text.len() <= MAX_CLIPBOARD_BYTES
        && !text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 验证边界按 UTF-8 字节计算，同时拒绝可隐藏控制序列而保留普通多行文本。
    ///
    /// @author kongweiguang
    #[test]
    fn clipboard_rejects_oversize_and_controls() {
        assert!(valid_clipboard(&"a".repeat(MAX_CLIPBOARD_BYTES)));
        assert!(!valid_clipboard(&"a".repeat(MAX_CLIPBOARD_BYTES + 1)));
        assert!(!valid_clipboard(&"中".repeat(MAX_CLIPBOARD_BYTES / 3 + 1)));
        assert!(!valid_clipboard("x\0y"));
        assert!(!valid_clipboard("x\u{1b}[31m"));
        assert!(!valid_clipboard("x\u{85}y"));
        assert!(valid_clipboard("中文\t行\r\n"));
    }

    /// 关闭期间仍要交付已合并的尾响，不能以取消 worker 代替完成该批次。
    ///
    /// @author kongweiguang
    #[tokio::test]
    async fn shutdown_drains_pending_bell_after_cooldown() {
        let (sender, mut receiver) = broadcast::channel(256);
        let publisher = HostSignalPublisher::new(sender);
        let session_id = SessionId::new();
        let stop = CancellationToken::new();
        let worker = tokio::spawn({
            let publisher = publisher.clone();
            let session_id = session_id.clone();
            let stop = stop.clone();
            async move { publisher.run_bells(session_id, stop).await }
        });
        publisher.publish_output(&session_id, Vec::new(), 1);
        assert!(matches!(
            receiver.try_recv(),
            Ok(TerminalHostSignal::Bell { count: 1, .. })
        ));
        publisher.publish_output(&session_id, Vec::new(), 2);
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .expect("worker deadline")
            .expect("worker joined");
        assert_eq!(
            receiver.try_recv().expect("drained bell"),
            TerminalHostSignal::Bell {
                session_id,
                count: 2
            }
        );
    }

    /// 紧邻的响铃可合并，静默时仍能交付，取消则结束任务。
    ///
    /// @author kongweiguang
    #[tokio::test]
    async fn bells_are_coalesced_and_worker_stops() {
        let (sender, mut receiver) = broadcast::channel(256);
        let publisher = HostSignalPublisher::new(sender);
        let session_id = SessionId::new();
        let stop = CancellationToken::new();
        let worker = tokio::spawn({
            let publisher = publisher.clone();
            let session_id = session_id.clone();
            let stop = stop.clone();
            async move { publisher.run_bells(session_id, stop).await }
        });
        let first_started = tokio::time::Instant::now();
        publisher.publish_output(&session_id, Vec::new(), 1);
        let signal = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("bell deadline")
            .expect("signal");
        assert_eq!(
            signal,
            TerminalHostSignal::Bell {
                session_id: session_id.clone(),
                count: 1
            }
        );
        publisher.publish_output(&session_id, Vec::new(), 1);
        publisher.publish_output(&session_id, Vec::new(), 2);
        let next = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("coalesced bell deadline")
            .expect("signal");
        assert_eq!(
            next,
            TerminalHostSignal::Bell {
                session_id,
                count: 3
            }
        );
        assert!(first_started.elapsed() >= Duration::from_millis(240));
        stop.cancel();
        worker.await.expect("worker joined");
    }
}

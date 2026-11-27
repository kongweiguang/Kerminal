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
    generation: Option<u64>,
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

    /// 限制外部终端向剪贴板注入的大小和控制字符；保留正常文本中的换行和制表符。
    ///
    /// @author kongweiguang
    pub(super) fn publish_output(
        &self,
        session_id: &SessionId,
        session_generation: u64,
        events: Vec<TerminalHostEvent>,
        bells: usize,
    ) {
        for event in events {
            match event {
                TerminalHostEvent::ClipboardStore { text, .. } if valid_clipboard(&text) => {
                    self.send(TerminalHostSignal::ClipboardWrite {
                        session_id: session_id.clone(),
                        session_generation,
                        text,
                    });
                }
                TerminalHostEvent::DesktopNotification { title, body } => {
                    self.send(TerminalHostSignal::DesktopNotification {
                        session_id: session_id.clone(),
                        session_generation,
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
            if state.generation != Some(session_generation) {
                // 不把旧 transport 的待发响铃合并到同一 SessionId 的新代次。
                state.generation = Some(session_generation);
                state.pending = 0;
                state.next_allowed = None;
            }
            state.pending = state.pending.saturating_add(bells);
            let now = Instant::now();
            if state.next_allowed.is_none_or(|deadline| now >= deadline) {
                let count = std::mem::take(&mut state.pending);
                state.next_allowed = Some(now + BELL_WINDOW);
                self.send(TerminalHostSignal::Bell {
                    session_id: session_id.clone(),
                    session_generation,
                    count,
                });
            } else {
                self.bell.changed.notify_one();
            }
        }
    }

    /// 每个 reader 只处理自己的代次，防止重连后旧响铃任务消费新 transport 的待发数量。
    ///
    /// @author kongweiguang
    pub(super) async fn run_bells(
        &self,
        session_id: SessionId,
        session_generation: u64,
        cancellation: CancellationToken,
    ) {
        loop {
            let deadline = {
                let state = self
                    .bell
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (state.generation == Some(session_generation) && state.pending > 0)
                    .then_some(state.next_allowed)
                    .flatten()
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
                    if state.generation == Some(session_generation) && state.pending > 0 && state.next_allowed.is_some_and(|deadline| now >= deadline) {
                        let count = std::mem::take(&mut state.pending);
                        state.next_allowed = Some(now + BELL_WINDOW);
                        self.send(TerminalHostSignal::Bell { session_id: session_id.clone(), session_generation, count });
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
            (state.generation == Some(session_generation) && state.pending > 0)
                .then_some(state.next_allowed)
                .flatten()
        };
        if let Some(deadline) = deadline {
            tokio::time::sleep_until(deadline).await;
            let mut state = self
                .bell
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.generation == Some(session_generation) && state.pending > 0 {
                let count = std::mem::take(&mut state.pending);
                state.next_allowed = Some(Instant::now() + BELL_WINDOW);
                self.send(TerminalHostSignal::Bell {
                    session_id,
                    session_generation,
                    count,
                });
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
#[path = "../../tests/unit/host_signals.rs"]
mod tests;

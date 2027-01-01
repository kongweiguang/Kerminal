//! The bounded delivery of host signals, clipboard verification, and simultaneous notification for each session are implemented.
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

/// A session's broadcast outlet and ring counter; the sender does not wait for subscriber or system notifications.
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
    /// Each session uses a separate accumulator, while sharing the bounded broadcasts of the manager.
    ///
    /// @author kongweiguang
    pub(super) fn new(sender: broadcast::Sender<TerminalHostSignal>) -> Self {
        Self {
            sender,
            bell: Arc::new(BellAccumulator::default()),
        }
    }

    /// Without waiting for the receiver, the oldest signal in the full queue is eliminated through the broadcast channel.
    ///
    /// @author kongweiguang
    pub(super) fn send(&self, signal: TerminalHostSignal) {
        let _ = self.sender.send(signal);
    }

    /// Limit the size and control characters that can be inserted into the clipboard by external terminals. Line breaks and tabs in regular text will be retained.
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
                // Do not merge the pending notifications from old transports into the same SessionId of new generations.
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

    /// Each reader only processes tasks belonging to its own generation, thereby preventing old ringing tasks from consuming the number of messages that should be sent by the new transport after a reconnection.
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
        // The already resolved trailing notifications are retained. All remaining tasks are still subject to the same absolute deadline set by the reader.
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

/// OSC 52 is considered an unreliable input value. Please exclude control characters such as C0, DEL, and C1 to prevent any terminal control sequences from being inserted into the clipboard.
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

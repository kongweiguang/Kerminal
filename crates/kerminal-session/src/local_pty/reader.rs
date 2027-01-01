//! Local PTY output reader; the bounded queue applies backpressure during operation, and continues to drain native outputs at the end of the process.
//!
//! @author kongweiguang

use std::collections::VecDeque;
use std::io::{self, Read};
use std::pin::Pin;
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll, Waker};

use tokio::io::{AsyncRead, ReadBuf};
use tokio::task::JoinHandle;

use super::expected_pty_end;

const OUTPUT_CHUNK_BYTES: usize = 4 * 1024;
const OUTPUT_QUEUE_CHUNKS: usize = 16;

/// It manages the mutual exclusion of shared bounded output queues. By incorporating `closing` under the same lock, the issue of waking up from Condvar states during certain periods can be resolved.
struct OutputQueueState {
    chunks: VecDeque<io::Result<Vec<u8>>>,
    closing: bool,
    producer_closed: bool,
    receiver_closed: bool,
    waker: Option<Waker>,
}

/// It allows for communication between blocking reader threads and bounded output queues on asynchronous consumers. Polling-based mechanisms are replaced with use of Condvar structures to achieve precise backpressure control.
struct OutputQueue {
    state: Mutex<OutputQueueState>,
    not_full: Condvar,
}

impl OutputQueue {
    /// Create shared queues with a fixed initial capacity, to avoid frequent expansion during operation.
    ///
    /// @author kongweiguang
    fn new() -> Self {
        Self {
            state: Mutex::new(OutputQueueState {
                chunks: VecDeque::with_capacity(OUTPUT_QUEUE_CHUNKS),
                closing: false,
                producer_closed: false,
                receiver_closed: false,
                waker: None,
            }),
            not_full: Condvar::new(),
        }
    }

    /// Acquire the queue lock, and restore internal consistency in case of lock poisoning. This helps prevent further panics during cleanup processes.
    ///
    /// @author kongweiguang
    fn lock_state(&self) -> std::sync::MutexGuard<'_, OutputQueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Used to immediately wake up PTY reader threads that are blocked in a full queue, without the need for polling timeout.
#[derive(Clone)]
pub(super) struct PtyOutputWake {
    queue: Arc<OutputQueue>,
}

impl PtyOutputWake {
    /// Mark "closing" within the same mutual exclusion domain and wake up all threads waiting for empty queues, thereby eliminating race conditions caused by premature awakenings.
    ///
    /// @author kongweiguang
    pub(super) fn mark_closing(&self) {
        let mut state = self.queue.lock_state();
        state.closing = true;
        drop(state);
        self.queue.not_full.notify_all();
    }
}

/// It acts as a dedicated sender that blocks the PTY reader. When a drop occurs, it signals to the asynchronous consumer that the EOF has been reached.
pub(super) struct PtyOutputSender {
    queue: Arc<OutputQueue>,
}

impl PtyOutputSender {
    /// In the running state, blocking occurs when the queue is empty, to maintain lossless backpressure. When explicitly disabled, any partially filled queues will be abandoned immediately, and statistical results will be returned.
    ///
    /// @author kongweiguang
    fn send(&self, message: io::Result<Vec<u8>>, closing: &AtomicBool) -> OutputSend {
        let mut state = self.queue.lock_state();
        loop {
            if state.receiver_closed {
                return OutputSend::ReceiverClosed;
            }
            if state.chunks.len() < OUTPUT_QUEUE_CHUNKS {
                state.chunks.push_back(message);
                let waker = state.waker.take();
                drop(state);
                if let Some(waker) = waker {
                    waker.wake();
                }
                return OutputSend::Queued;
            }
            if state.closing || closing.load(Ordering::Acquire) {
                return OutputSend::DiscardedAfterEnd;
            }
            state = self
                .queue
                .not_full
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

impl Drop for PtyOutputSender {
    /// When the sending end completes its operation, set the EOF flag and wake up the asynchronous reading end. This prevents `poll_read` from remaining in a suspended state indefinitely.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        let mut state = self.queue.lock_state();
        state.producer_closed = true;
        let waker = state.waker.take();
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// It serves as a bounded asynchronous receiver for native PTY readers. Data is retained in the order in which it is sent by individual writers.
pub(super) struct PtyOutputReader {
    queue: Arc<OutputQueue>,
    current: Vec<u8>,
    offset: usize,
    finished: bool,
}

impl Drop for PtyOutputReader {
    /// When the consumer terminates the process prematurely, the corresponding production thread is immediately stopped from continuing to wait, thereby preventing the system from getting stuck due to a full queue.
    ///
    /// @author kongweiguang
    fn drop(&mut self) {
        let mut state = self.queue.lock_state();
        state.receiver_closed = true;
        state.waker.take();
        drop(state);
        self.queue.not_full.notify_all();
    }
}

/// The PTY output includes statistics on transmission and disposal during the closing phase, which are useful for lifecycle diagnostics.
#[derive(Debug, Default)]
pub(super) struct PtyReaderStats {
    pub(super) bytes_read: u64,
    pub(super) bytes_queued: u64,
    pub(super) end_tail_discarded_bytes: u64,
}

/// Establish a fixed-capacity output channel and close the wake-up handle; when closed, the backpressure caused by a full queue can be immediately relieved, allowing continued drain of PTT.
///
/// @author kongweiguang
pub(super) fn output_reader_channel() -> (PtyOutputReader, PtyOutputSender, PtyOutputWake) {
    let queue = Arc::new(OutputQueue::new());
    (
        PtyOutputReader {
            queue: Arc::clone(&queue),
            current: Vec::new(),
            offset: 0,
            finished: false,
        },
        PtyOutputSender {
            queue: Arc::clone(&queue),
        },
        PtyOutputWake { queue },
    )
}

impl AsyncRead for PtyOutputReader {
    /// When the asynchronous caller reads from the bounded queue, any PTY production threads that are blocked due to backpressure will be awakened immediately after each task is completed.
    ///
    /// @author kongweiguang
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if output.remaining() == 0 || self.finished {
            return Poll::Ready(Ok(()));
        }

        loop {
            if self.offset < self.current.len() {
                let available = &self.current[self.offset..];
                let count = available.len().min(output.remaining());
                output.put_slice(&available[..count]);
                self.offset += count;
                return Poll::Ready(Ok(()));
            }

            self.current.clear();
            self.offset = 0;

            enum QueuePoll {
                Item(io::Result<Vec<u8>>),
                Eof,
                Pending,
            }

            let polled = {
                let mut state = self.queue.lock_state();
                if let Some(item) = state.chunks.pop_front() {
                    drop(state);
                    self.queue.not_full.notify_one();
                    QueuePoll::Item(item)
                } else if state.producer_closed {
                    QueuePoll::Eof
                } else {
                    match &mut state.waker {
                        Some(existing) if existing.will_wake(context.waker()) => {}
                        slot => *slot = Some(context.waker().clone()),
                    }
                    QueuePoll::Pending
                }
            };

            match polled {
                QueuePoll::Item(Ok(chunk)) => self.current = chunk,
                QueuePoll::Item(Err(error)) => {
                    self.finished = true;
                    return Poll::Ready(Err(error));
                }
                QueuePoll::Eof => {
                    self.finished = true;
                    return Poll::Ready(Ok(()));
                }
                QueuePoll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Read PTY from the blocking pool. In the running state, wait for a finite capacity before proceeding. In the terminated state, discard the last element in the full queue and continue reading until reaching the end of the file.
///
/// @author kongweiguang
pub(super) fn spawn_pty_reader(
    mut pty_reader: Box<dyn Read + Send>,
    sender: PtyOutputSender,
    closing: Arc<AtomicBool>,
    child_exited: Arc<AtomicBool>,
) -> JoinHandle<io::Result<PtyReaderStats>> {
    tokio::task::spawn_blocking(move || {
        let mut stats = PtyReaderStats::default();
        let mut buffer = [0_u8; OUTPUT_CHUNK_BYTES];
        let mut consumer_closed_while_running = false;

        loop {
            let count = match pty_reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if expected_pty_end(&error, &closing, &child_exited) => break,
                Err(error) => {
                    let marker = io::Error::new(error.kind(), "本地 PTY 输出读取失败");
                    let _ = sender.send(Err(marker), &closing);
                    return Err(error);
                }
            };

            stats.bytes_read = stats.bytes_read.saturating_add(count as u64);
            if consumer_closed_while_running {
                if is_closing(&closing) {
                    stats.end_tail_discarded_bytes =
                        stats.end_tail_discarded_bytes.saturating_add(count as u64);
                }
                continue;
            }

            let chunk = buffer[..count].to_vec();
            match sender.send(Ok(chunk), &closing) {
                OutputSend::Queued => {
                    stats.bytes_queued = stats.bytes_queued.saturating_add(count as u64);
                }
                OutputSend::DiscardedAfterEnd => {
                    stats.end_tail_discarded_bytes =
                        stats.end_tail_discarded_bytes.saturating_add(count as u64);
                }
                OutputSend::ReceiverClosed => {
                    consumer_closed_while_running = !is_closing(&closing);
                    if !consumer_closed_while_running {
                        stats.end_tail_discarded_bytes =
                            stats.end_tail_discarded_bytes.saturating_add(count as u64);
                    }
                }
            }
        }

        if consumer_closed_while_running {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "本地 PTY 输出接收端在会话运行期间关闭；原生输出已持续 drain",
            ));
        }

        Ok(stats)
    })
}

/// Only explicitly closing a queue is considered an acceptable way to discard the lifecycle boundaries at the end of the queue. Natural exit still maintains lossless backpressure.
///
/// @author kongweiguang
fn is_closing(closing: &AtomicBool) -> bool {
    closing.load(Ordering::Acquire)
}

/// Mark the results of each bounded channel delivery, distinguishing between cases where data can be pushed back, data is discarded at the end of the channel, and the data disappears at the receiving end.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputSend {
    Queued,
    DiscardedAfterEnd,
    ReceiverClosed,
}

#[cfg(test)]
#[path = "../../tests/support/local_pty_output_reader.rs"]
mod tests;

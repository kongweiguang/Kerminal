//! 本地 PTY 输出 reader；有界队列在运行态施加背压，结束态持续 drain 原生输出。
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

/// 共享有界输出队列的互斥状态；将 `closing` 纳入同一把锁可根除 Condvar 丢唤醒窗口。
struct OutputQueueState {
    chunks: VecDeque<io::Result<Vec<u8>>>,
    closing: bool,
    producer_closed: bool,
    receiver_closed: bool,
    waker: Option<Waker>,
}

/// 跨阻塞 reader 线程与异步消费端的有界输出队列；以 Condvar 替代轮询 sleep 实现精确背压。
struct OutputQueue {
    state: Mutex<OutputQueueState>,
    not_full: Condvar,
}

impl OutputQueue {
    /// 创建固定初始容量的共享队列，避免运行期频繁扩容。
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

    /// 获取队列锁并在锁中毒时恢复内部一致性，避免清理路径二次 panic。
    ///
    /// @author kongweiguang
    fn lock_state(&self) -> std::sync::MutexGuard<'_, OutputQueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 供关闭路径即时唤醒阻塞在满队列上的 PTY reader 线程，无需轮询超时。
#[derive(Clone)]
pub(super) struct PtyOutputWake {
    queue: Arc<OutputQueue>,
}

impl PtyOutputWake {
    /// 在同一互斥域内标记 closing 并唤醒所有等待队列空位的生产线程，消除丢唤醒竞态。
    ///
    /// @author kongweiguang
    pub(super) fn mark_closing(&self) {
        let mut state = self.queue.lock_state();
        state.closing = true;
        drop(state);
        self.queue.not_full.notify_all();
    }
}

/// 阻塞 PTY reader 的专属发送端；Drop 时通知异步消费端到达 EOF。
pub(super) struct PtyOutputSender {
    queue: Arc<OutputQueue>,
}

impl PtyOutputSender {
    /// 运行态阻塞等待队列空位以保留无损背压；显式关闭时立即放弃满队列尾部并返回统计结果。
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
    /// 发送端结束时置位 EOF 并唤醒异步读端，避免 `poll_read` 永久挂起。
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

/// 原生 PTY reader 的有界异步接收端；顺序按单个 writer 的投递顺序保留。
pub(super) struct PtyOutputReader {
    queue: Arc<OutputQueue>,
    current: Vec<u8>,
    offset: usize,
    finished: bool,
}

impl Drop for PtyOutputReader {
    /// 消费端提前销毁时立刻解除生产线程等待，防止关闭路径卡死在满队列上。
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

/// PTY 输出的传递与关闭期舍弃统计，供生命周期诊断使用。
#[derive(Debug, Default)]
pub(super) struct PtyReaderStats {
    pub(super) bytes_read: u64,
    pub(super) bytes_queued: u64,
    pub(super) end_tail_discarded_bytes: u64,
}

/// 建立固定容量的输出通道与关闭唤醒句柄；关闭时可即时解除满队列背压并继续 drain PTY。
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
    /// 在异步调用方读取有界队列，每次出队后立即唤醒阻塞在背压上的 PTY 生产线程。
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

/// 在阻塞池读取 PTY；运行态有序等待有界容量，结束态丢弃满队列后的尾部并继续读至 EOF。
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

/// 仅把显式关闭视为允许舍弃有界队列尾部的生命周期边界，自然退出仍保持 lossless backpressure。
///
/// @author kongweiguang
fn is_closing(closing: &AtomicBool) -> bool {
    closing.load(Ordering::Acquire)
}

/// 标记每次有界通道投递的结果，区分可回压、关闭尾部舍弃和接收端消失。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputSend {
    Queued,
    DiscardedAfterEnd,
    ReceiverClosed,
}

#[cfg(test)]
#[path = "../../tests/support/local_pty_output_reader.rs"]
mod tests;

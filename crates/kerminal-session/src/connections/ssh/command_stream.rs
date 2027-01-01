//! Bidirectional command stream implementation for SSH exec channels; does not handle connection authentication, routing, or channel admission.
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    connections::{
        CommandEvent, CommandInputHandle, CommandStreamHandle, RemoteCommandInput,
        RemoteCommandStream,
    },
};
use russh::{ChannelMsg, client::Msg};
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use super::{CLOSE_OPERATION_TIMEOUT, RusshPeer, russh_error};

const STREAM_BUFFER: usize = 32;

/// Wraps channel halves already confirmed by session requests into a command stream, never re-running any admission decision.
pub(super) fn from_channel(
    reader: russh::ChannelReadHalf,
    writer: russh::ChannelWriteHalf<Msg>,
    peer: Arc<RusshPeer>,
    pump_cancel: CancellationToken,
    initial_events: Vec<CommandEvent>,
) -> CommandStreamHandle {
    let (tx, receiver) = mpsc::channel(STREAM_BUFFER);
    let input = Arc::new(RusshCommandInput {
        writer: Arc::new(writer),
        write_lock: Mutex::new(()),
        stdin_closed: AtomicBool::new(false),
        channel_closed: AtomicBool::new(false),
        cancel: pump_cancel.clone(),
    });
    let pump = spawn_command_reader(
        reader,
        tx,
        Arc::clone(&input),
        pump_cancel.clone(),
        initial_events,
    );
    CommandStreamHandle::new(Box::new(RusshCommandStream {
        receiver,
        input,
        pump_cancel,
        pump: Some(pump),
        _peer: peer,
    }))
}

/// The bounded command read pump preserves stdout/stderr ordering and handles exit status separately from EOF.
fn spawn_command_reader(
    mut channel: russh::ChannelReadHalf,
    tx: mpsc::Sender<CommandEvent>,
    input: Arc<RusshCommandInput>,
    cancel: CancellationToken,
    initial_events: Vec<CommandEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut exited = initial_events
            .iter()
            .any(|event| matches!(event, CommandEvent::Exited { .. }));
        let mut close_channel = false;
        for event in initial_events {
            if !send_command_event(&tx, &cancel, event).await {
                close_channel = true;
                break;
            }
        }
        if close_channel {
            let _ = tokio::time::timeout(CLOSE_OPERATION_TIMEOUT, input.close_channel()).await;
            return;
        }
        loop {
            let message = tokio::select! {
                _ = cancel.cancelled() => {
                    close_channel = true;
                    break;
                }
                message = channel.wait() => message,
            };
            match message {
                Some(ChannelMsg::Data { data }) => {
                    if !send_command_event(&tx, &cancel, CommandEvent::Stdout(data.to_vec())).await
                    {
                        close_channel = true;
                        break;
                    }
                }
                Some(ChannelMsg::ExtendedData { data, .. }) => {
                    if !send_command_event(&tx, &cancel, CommandEvent::Stderr(data.to_vec())).await
                    {
                        close_channel = true;
                        break;
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    if !exited {
                        exited = true;
                        if !send_command_event(
                            &tx,
                            &cancel,
                            CommandEvent::Exited {
                                code: Some(exit_status),
                                signal: None,
                            },
                        )
                        .await
                        {
                            close_channel = true;
                            break;
                        }
                    }
                }
                Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                    if !exited {
                        exited = true;
                        if !send_command_event(
                            &tx,
                            &cancel,
                            CommandEvent::Exited {
                                code: None,
                                signal: Some(format!("{signal_name:?}")),
                            },
                        )
                        .await
                        {
                            close_channel = true;
                            break;
                        }
                    }
                }
                Some(ChannelMsg::Eof) => continue,
                Some(ChannelMsg::Close) | None => break,
                _ => {}
            }
        }
        if close_channel {
            let _ = tokio::time::timeout(CLOSE_OPERATION_TIMEOUT, input.close_channel()).await;
            return;
        }
        if !exited
            && !send_command_event(
                &tx,
                &cancel,
                CommandEvent::Exited {
                    code: None,
                    signal: None,
                },
            )
            .await
        {
            let _ = tokio::time::timeout(CLOSE_OPERATION_TIMEOUT, input.close_channel()).await;
        }
    })
}

/// Lets backpressure on the bounded event queue be interruptible by channel cancellation, so the read pump cannot hang forever in send during close.
async fn send_command_event(
    sender: &mpsc::Sender<CommandEvent>,
    cancel: &CancellationToken,
    event: CommandEvent,
) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        result = sender.send(event) => result.is_ok(),
    }
}

/// stdin is writable only while the channel owner is held; close_stdin sends SSH EOF but keeps output reading alive.
struct RusshCommandStream {
    receiver: mpsc::Receiver<CommandEvent>,
    input: Arc<RusshCommandInput>,
    pump_cancel: CancellationToken,
    pump: Option<JoinHandle<()>>,
    _peer: Arc<RusshPeer>,
}

#[async_trait]
impl RemoteCommandStream for RusshCommandStream {
    /// Awaits the next remote output or exit event; returns None only when the channel has ended and events are exhausted.
    async fn next_event(&mut self) -> AppResult<Option<CommandEvent>> {
        Ok(self.receiver.recv().await)
    }

    /// Returns the shared writer handle so upper layers can read output and write remote stdin concurrently.
    fn input_handle(&self) -> CommandInputHandle {
        CommandInputHandle::new(self.input.clone())
    }

    /// Convenience entry using an independent finite budget; callers supply a shared deadline when multiple resources are involved.
    async fn close(&mut self) -> AppResult<()> {
        self.close_until(tokio::time::Instant::now() + CLOSE_OPERATION_TIMEOUT)
            .await
    }

    /// Cancels the command read pump and closes the channel and joins the task within the same deadline; on timeout the JoinHandle is kept for retry.
    async fn close_until(&mut self, deadline: tokio::time::Instant) -> AppResult<()> {
        self.pump_cancel.cancel();
        if tokio::time::Instant::now() >= deadline {
            return Err(AppError::timeout("SSH exec channel close deadline"));
        }

        let input = Arc::clone(&self.input);
        let close_channel = input.close_channel_until(deadline);
        let (channel_result, pump_result) = match self.pump.as_mut() {
            Some(pump) => {
                let (channel_result, pump_result) = tokio::join!(
                    tokio::time::timeout_at(deadline, close_channel),
                    tokio::time::timeout_at(deadline, pump),
                );
                (channel_result, Some(pump_result))
            }
            None => (tokio::time::timeout_at(deadline, close_channel).await, None),
        };

        let mut first_error = match channel_result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some(AppError::timeout("SSH exec channel close")),
        };
        match pump_result {
            Some(Ok(Ok(()))) => {
                self.pump.take();
            }
            Some(Ok(Err(error))) => {
                self.pump.take();
                first_error.get_or_insert_with(|| {
                    AppError::infrastructure_with_source("SSH exec reader task failed", error)
                });
            }
            Some(Err(_)) => {
                first_error.get_or_insert_with(|| AppError::timeout("SSH exec reader shutdown"));
            }
            None => {}
        }
        first_error.map_or(Ok(()), Err)
    }
}

/// Concurrently cloneable russh stdin writer; send ordering on the same channel is determined by a single lock.
struct RusshCommandInput {
    writer: Arc<russh::ChannelWriteHalf<Msg>>,
    write_lock: Mutex<()>,
    stdin_closed: AtomicBool,
    channel_closed: AtomicBool,
    cancel: CancellationToken,
}

impl RusshCommandInput {
    /// Idempotently closes the channel with a finite default budget, used by the background read pump for cancellation and queue failures.
    async fn close_channel(&self) -> AppResult<()> {
        self.close_channel_until(tokio::time::Instant::now() + CLOSE_OPERATION_TIMEOUT)
            .await
    }

    /// Acquires the stdin write lock and closes the channel within the unified deadline; on timeout the atomic state is preserved for retry.
    async fn close_channel_until(&self, deadline: tokio::time::Instant) -> AppResult<()> {
        let _guard = tokio::time::timeout_at(deadline, self.write_lock.lock())
            .await
            .map_err(|_| AppError::timeout("SSH exec channel write lock"))?;
        if self.channel_closed.load(Ordering::Acquire) {
            return Ok(());
        }
        tokio::time::timeout_at(deadline, self.writer.close())
            .await
            .map_err(|_| AppError::timeout("SSH exec channel close"))?
            .map_err(|error| russh_error("SSH exec channel close failed", error))?;
        self.channel_closed.store(true, Ordering::Release);
        Ok(())
    }
}

#[async_trait]
impl RemoteCommandInput for RusshCommandInput {
    /// Writes can be cancelled by command close; the sequencing lock prevents concurrent calls from reordering remote input bytes.
    async fn write_stdin(&self, bytes: Vec<u8>) -> AppResult<()> {
        let _guard = tokio::select! {
            _ = self.cancel.cancelled() => return Err(AppError::cancelled("SSH exec input was closed")),
            guard = self.write_lock.lock() => guard,
        };
        if self.stdin_closed.load(Ordering::Acquire) {
            return Err(AppError::conflict("SSH exec stdin is already closed"));
        }
        tokio::select! {
            _ = self.cancel.cancelled() => Err(AppError::cancelled("SSH exec input was closed")),
            result = self.writer.data_bytes(bytes) => result.map_err(|error| russh_error("SSH exec stdin write failed", error)),
        }
    }

    /// Sends SSH EOF exactly once under the same write-ordering lock, preserving the output read pump and parent connection.
    async fn close_stdin(&self) -> AppResult<()> {
        let _guard = tokio::select! {
            _ = self.cancel.cancelled() => return Err(AppError::cancelled("SSH exec input was closed")),
            guard = self.write_lock.lock() => guard,
        };
        if self.stdin_closed.load(Ordering::Acquire) {
            return Ok(());
        }
        tokio::select! {
            _ = self.cancel.cancelled() => Err(AppError::cancelled("SSH exec input was closed")),
            result = self.writer.eof() => {
                result.map_err(|error| russh_error("SSH exec stdin EOF failed", error))?;
                self.stdin_closed.store(true, Ordering::Release);
                Ok(())
            }
        }
    }
}

impl Drop for RusshCommandStream {
    /// Dropping the owner cancels the current exec read pump; the pump itself attempts to close this channel at runtime.
    fn drop(&mut self) {
        self.pump_cancel.cancel();
    }
}

//! Helpers for awaiting SSH channel request replies: reuse the unified deadline/cancellation semantics and initialization buffer bound.
//!
//! @author kongweiguang

use std::time::Duration;

use kerminal_application::{AppError, AppResult, connections::CommandEvent};
use russh::{ChannelMsg, client::Msg};
use tokio_util::sync::CancellationToken;

use super::{CLOSE_OPERATION_TIMEOUT, MAX_SUBSYSTEM_SETUP_BYTES};

/// Best-effort close of a single failed channel with a fixed bound; the cleanup path must not swallow the outer request's error.
pub(super) async fn close_channel_best_effort(channel: &mut russh::Channel<Msg>) {
    let _ = tokio::time::timeout(CLOSE_OPERATION_TIMEOUT, channel.close()).await;
}

/// Reads the next channel message within an absolute deadline, uniformly handling cancellation, close signals, and timeout finalization.
///
/// @author kongweiguang
async fn next_channel_reply(
    channel: &mut russh::Channel<Msg>,
    cancel: &CancellationToken,
    shutdown: Option<&CancellationToken>,
    deadline: tokio::time::Instant,
    cancel_message: &'static str,
    timeout_operation: &'static str,
) -> AppResult<Option<ChannelMsg>> {
    if tokio::time::Instant::now() >= deadline {
        close_channel_best_effort(channel).await;
        return Err(AppError::timeout(timeout_operation));
    }
    let message = match shutdown {
        Some(shutdown) => tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                close_channel_best_effort(channel).await;
                return Err(AppError::cancelled(cancel_message));
            }
            _ = shutdown.cancelled() => {
                close_channel_best_effort(channel).await;
                return Err(AppError::cancelled("SSH lease is closing"));
            }
            result = tokio::time::timeout_at(deadline, channel.wait()) => result,
        },
        None => tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                close_channel_best_effort(channel).await;
                return Err(AppError::cancelled(cancel_message));
            }
            result = tokio::time::timeout_at(deadline, channel.wait()) => result,
        },
    };
    match message {
        Ok(message) => Ok(message),
        Err(_) => {
            close_channel_best_effort(channel).await;
            Err(AppError::timeout(timeout_operation))
        }
    }
}

/// Waits for the explicit reply to the Agent request; that reply must not be mistaken for the result of a later PTY request.
///
/// @author kongweiguang
pub(super) async fn await_agent_forward_reply(
    channel: &mut russh::Channel<Msg>,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
    timeout: Duration,
) -> AppResult<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let message = next_channel_reply(
            channel,
            cancel,
            Some(shutdown),
            deadline,
            "SSH Agent 转发请求已取消",
            "SSH Agent 转发确认",
        )
        .await?;
        match message {
            Some(ChannelMsg::Success) => return Ok(()),
            Some(ChannelMsg::Failure) => {
                close_channel_best_effort(channel).await;
                return Err(AppError::unsupported("远端拒绝 SSH Agent 转发"));
            }
            Some(
                ChannelMsg::Data { .. }
                | ChannelMsg::ExtendedData { .. }
                | ChannelMsg::ExitStatus { .. }
                | ChannelMsg::ExitSignal { .. }
                | ChannelMsg::Eof
                | ChannelMsg::Close,
            )
            | None => {
                close_channel_best_effort(channel).await;
                return Err(AppError::infrastructure(
                    "SSH Agent 转发确认前通道已输出或关闭",
                ));
            }
            Some(_) => {}
        }
    }
}

/// Waits for server Success/Failure on the request session channel, avoiding treating an unacknowledged exec as a successful start.
pub(super) async fn await_session_request_reply(
    mut channel: russh::Channel<Msg>,
    cancel: &CancellationToken,
    timeout: Duration,
) -> AppResult<(russh::Channel<Msg>, Vec<CommandEvent>)> {
    let mut initial_events = Vec::new();
    let mut initial_bytes = 0usize;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let message = next_channel_reply(
            &mut channel,
            cancel,
            None,
            deadline,
            "SSH session request cancelled",
            "SSH exec request confirmation",
        )
        .await?;
        match message {
            Some(ChannelMsg::Success) => return Ok((channel, initial_events)),
            Some(ChannelMsg::Failure) => {
                close_channel_best_effort(&mut channel).await;
                return Err(AppError::unsupported(
                    "Remote server rejected the SSH exec request",
                ));
            }
            Some(ChannelMsg::Data { data }) => {
                initial_bytes = initial_bytes.saturating_add(data.len());
                if initial_bytes > MAX_SUBSYSTEM_SETUP_BYTES {
                    close_channel_best_effort(&mut channel).await;
                    return Err(AppError::infrastructure(
                        "SSH exec setup output exceeded its buffer limit",
                    ));
                }
                initial_events.push(CommandEvent::Stdout(data.to_vec()));
            }
            Some(ChannelMsg::ExtendedData { data, .. }) => {
                initial_bytes = initial_bytes.saturating_add(data.len());
                if initial_bytes > MAX_SUBSYSTEM_SETUP_BYTES {
                    close_channel_best_effort(&mut channel).await;
                    return Err(AppError::infrastructure(
                        "SSH exec setup output exceeded its buffer limit",
                    ));
                }
                initial_events.push(CommandEvent::Stderr(data.to_vec()));
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                initial_events.push(CommandEvent::Exited {
                    code: Some(exit_status),
                    signal: None,
                });
            }
            Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                initial_events.push(CommandEvent::Exited {
                    code: None,
                    signal: Some(format!("{signal_name:?}")),
                });
            }
            Some(ChannelMsg::Eof) => {}
            Some(ChannelMsg::Close) | None => {
                return Err(AppError::infrastructure(
                    "SSH exec channel closed before request confirmation",
                ));
            }
            Some(_) => {}
        }
    }
}

/// Waits for SFTP subsystem acceptance while preserving protocol bytes that arrived before confirmation, so the initialization packet is not lost.
pub(super) async fn await_subsystem_reply(
    mut channel: russh::Channel<Msg>,
    cancel: &CancellationToken,
    timeout: Duration,
) -> AppResult<(russh::Channel<Msg>, Vec<u8>)> {
    let mut initial_data = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let message = next_channel_reply(
            &mut channel,
            cancel,
            None,
            deadline,
            "SSH SFTP subsystem request cancelled",
            "SSH SFTP subsystem confirmation",
        )
        .await?;
        match message {
            Some(ChannelMsg::Success) => return Ok((channel, initial_data)),
            Some(ChannelMsg::Failure) => {
                close_channel_best_effort(&mut channel).await;
                return Err(AppError::capability_not_supported("SFTP subsystem"));
            }
            Some(ChannelMsg::Data { data }) => {
                if initial_data.len().saturating_add(data.len()) > MAX_SUBSYSTEM_SETUP_BYTES {
                    close_channel_best_effort(&mut channel).await;
                    return Err(AppError::infrastructure(
                        "SSH SFTP setup output exceeded its buffer limit",
                    ));
                }
                initial_data.extend_from_slice(&data);
            }
            Some(ChannelMsg::ExtendedData { .. }) => {}
            Some(ChannelMsg::Close) | None => {
                return Err(AppError::infrastructure(
                    "SSH SFTP channel closed before subsystem confirmation",
                ));
            }
            Some(_) => {}
        }
    }
}

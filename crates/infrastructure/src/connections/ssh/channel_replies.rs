//! SSH channel 请求回执等待辅助：复用统一的 deadline/取消语义与初始化缓冲上限。
//!
//! @author kongweiguang

use std::time::Duration;

use kerminal_application::{AppError, AppResult, connections::CommandEvent};
use russh::{ChannelMsg, client::Msg};
use tokio_util::sync::CancellationToken;

use super::{CLOSE_OPERATION_TIMEOUT, MAX_SUBSYSTEM_SETUP_BYTES};

/// 尽力关闭单个失败通道并设置固定上界，清理路径不能吞掉外层请求的错误。
pub(super) async fn close_channel_best_effort(channel: &mut russh::Channel<Msg>) {
    let _ = tokio::time::timeout(CLOSE_OPERATION_TIMEOUT, channel.close()).await;
}

/// 在绝对 deadline 内读取下一条 channel 消息，统一处理取消、关闭信号与超时收尾。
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

/// 等待 Agent 请求的明确回执，不能把该回执误认成后续 PTY 请求的结果。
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

/// 在 request session channel 上等待服务器 Success/Failure，避免把未受理的 exec 当作成功启动。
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

/// 等待 SFTP subsystem 受理，并保留确认前已到达的协议字节以免丢失初始化包。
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

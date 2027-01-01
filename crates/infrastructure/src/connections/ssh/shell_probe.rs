//! SSH 认证后只读 shell 方言探测：用随机 nonce 标记在有限预算与缓冲上限内识别远端 shell。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use kerminal_application::{
    AppError, AppResult,
    connections::{RemoteShellDialect, RemoteShellKind},
};
use russh::{ChannelMsg, client::Msg};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::RusshPeerSession;

const MAX_SHELL_PROBE_OUTPUT_BYTES: usize = 16 * 1024;
const POSIX_SHELL_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const FALLBACK_SHELL_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const SHELL_PROBE_CLOSE_TIMEOUT: Duration = Duration::from_millis(100);

/// 探测确认的远端 shell 类型与命令编码方言。
pub(super) struct DetectedShell {
    pub(super) kind: RemoteShellKind,
    pub(super) dialect: RemoteShellDialect,
}

/// shell 探测结果：失败只保留静态分类原因，不把远端 stdout/stderr 混入日志或错误。
pub(super) enum ShellProbeOutcome {
    Detected(DetectedShell),
    Unrecognized(&'static str),
}

enum ShellProbeCommandOutcome {
    Output(Vec<u8>),
    TimedOut,
    OutputLimitExceeded,
    Rejected,
    NonZeroExit,
    ChannelFailed,
}

impl ShellProbeCommandOutcome {
    /// 只暴露静态失败分类用于诊断日志，不记录远端 stdout/stderr 文本。
    ///
    /// @author kongweiguang
    const fn failure_reason(&self) -> &'static str {
        match self {
            Self::Output(_) => "marker_not_found",
            Self::TimedOut => "timeout",
            Self::OutputLimitExceeded => "output_limit_exceeded",
            Self::Rejected => "exec_rejected",
            Self::NonZeroExit => "non_zero_exit",
            Self::ChannelFailed => "channel_open_failed",
        }
    }
}

/// 认证后仅执行常量只读探针；连接内缓存结果供安全参数编码和 shell bootstrap 使用。
///
/// POSIX 探测给予更宽松的公网预算，避免慢链路或重连抖动下过早超时降级为无集成 shell；
/// 输出在 16 KiB 有界上限内允许启动脚本杂讯，仅接受独立行上的随机 nonce 标记。
///
/// @author kongweiguang
pub(super) async fn probe_remote_shell(
    session: &Arc<RusshPeerSession>,
    preferred_dialect: RemoteShellDialect,
    timeout: Duration,
    cancel: &CancellationToken,
) -> AppResult<ShellProbeOutcome> {
    let deadline = tokio::time::Instant::now() + timeout;
    let cleanup_deadline = deadline + SHELL_PROBE_CLOSE_TIMEOUT;
    let nonce = Uuid::new_v4().simple().to_string();
    let bash_marker = format!("KERM_BASH_{nonce}");
    let zsh_marker = format!("KERM_ZSH_{nonce}");
    let posix_marker = format!("KERM_POSIX_{nonce}");
    let fish_marker = format!("KERM_FISH_{nonce}");
    let powershell_marker = format!("KERM_POWERSHELL_{nonce}");
    let posix_command = format!(
        "if [ -n \"${{BASH_VERSION-}}\" ]; then printf '%s\\n' '{bash_marker}'; elif [ -n \"${{ZSH_VERSION-}}\" ]; then printf '%s\\n' '{zsh_marker}'; else printf '%s\\n' '{posix_marker}'; fi"
    );
    let posix_deadline = if preferred_dialect == RemoteShellDialect::Posix {
        deadline
    } else {
        (tokio::time::Instant::now() + POSIX_SHELL_PROBE_TIMEOUT).min(deadline)
    };
    let posix_outcome = run_shell_probe_command(
        session,
        &posix_command,
        cancel,
        posix_deadline,
        cleanup_deadline,
    )
    .await?;
    let mut last_reason = posix_outcome.failure_reason();
    if let ShellProbeCommandOutcome::Output(output) = posix_outcome {
        if output_has_exact_marker(&output, &bash_marker) {
            return Ok(ShellProbeOutcome::Detected(DetectedShell {
                kind: RemoteShellKind::Bash,
                dialect: RemoteShellDialect::Posix,
            }));
        }
        if output_has_exact_marker(&output, &zsh_marker) {
            return Ok(ShellProbeOutcome::Detected(DetectedShell {
                kind: RemoteShellKind::Zsh,
                dialect: RemoteShellDialect::Posix,
            }));
        }
        if output_has_exact_marker(&output, &posix_marker) {
            return Ok(ShellProbeOutcome::Detected(DetectedShell {
                kind: RemoteShellKind::Other,
                dialect: RemoteShellDialect::Posix,
            }));
        }
    }

    if tokio::time::Instant::now() >= deadline {
        return Ok(ShellProbeOutcome::Unrecognized(last_reason));
    }
    let fish_command = format!("if set -q FISH_VERSION; printf '%s\\n' '{fish_marker}'; end");
    let fish_deadline = (tokio::time::Instant::now() + FALLBACK_SHELL_PROBE_TIMEOUT).min(deadline);
    let fish_outcome = run_shell_probe_command(
        session,
        &fish_command,
        cancel,
        fish_deadline,
        cleanup_deadline,
    )
    .await?;
    if let ShellProbeCommandOutcome::Output(output) = &fish_outcome
        && output_has_exact_marker(output, &fish_marker)
    {
        return Ok(ShellProbeOutcome::Detected(DetectedShell {
            kind: RemoteShellKind::Fish,
            dialect: RemoteShellDialect::Fish,
        }));
    }
    if last_reason == "non_zero_exit" || last_reason == "marker_not_found" {
        last_reason = fish_outcome.failure_reason();
    }
    if tokio::time::Instant::now() >= deadline {
        return Ok(ShellProbeOutcome::Unrecognized(last_reason));
    }
    let powershell_command =
        format!("if ($PSVersionTable) {{ [Console]::Out.WriteLine('{powershell_marker}') }}");
    let powershell_outcome = run_shell_probe_command(
        session,
        &powershell_command,
        cancel,
        deadline,
        cleanup_deadline,
    )
    .await?;
    if let ShellProbeCommandOutcome::Output(output) = &powershell_outcome
        && output_has_exact_marker(output, &powershell_marker)
    {
        Ok(ShellProbeOutcome::Detected(DetectedShell {
            kind: RemoteShellKind::PowerShell,
            dialect: RemoteShellDialect::PowerShell,
        }))
    } else {
        if last_reason == "non_zero_exit" || last_reason == "marker_not_found" {
            last_reason = powershell_outcome.failure_reason();
        }
        Ok(ShellProbeOutcome::Unrecognized(last_reason))
    }
}

/// 打开临时 exec channel 并在单一 deadline 下限制响应大小，探测失败不妨碍普通 shell 登录。
///
/// 收到 Success、ExitStatus 与 EOF 后即满足“不再有后续输出且进程已退出”的语义，主动收尾
/// 关闭通道，不因远端或代理滞后发送 Close 而把已完成的探测误判为超时。
///
/// @author kongweiguang
async fn run_shell_probe_command(
    session: &Arc<RusshPeerSession>,
    command: &str,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
    cleanup_deadline: tokio::time::Instant,
) -> AppResult<ShellProbeCommandOutcome> {
    let handle = tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::cancelled("SSH shell probe cancelled")),
        result = tokio::time::timeout_at(deadline, session.handle.lock()) => match result {
            Ok(handle) => handle,
            Err(_) => return Ok(ShellProbeCommandOutcome::TimedOut),
        },
    };
    let mut channel = tokio::select! {
        _ = cancel.cancelled() => return Err(AppError::cancelled("SSH shell probe cancelled")),
        result = tokio::time::timeout_at(deadline, handle.channel_open_session()) => match result {
            Ok(Ok(channel)) => channel,
            Ok(Err(_)) => return Ok(ShellProbeCommandOutcome::ChannelFailed),
            Err(_) => return Ok(ShellProbeCommandOutcome::TimedOut),
        },
    };
    drop(handle);
    let request = tokio::select! {
        _ = cancel.cancelled() => {
            close_probe_channel(&mut channel, cleanup_deadline).await;
            return Err(AppError::cancelled("SSH shell probe cancelled"));
        }
        result = tokio::time::timeout_at(deadline, channel.exec(true, command.as_bytes().to_vec())) => result,
    };
    match request {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            close_probe_channel(&mut channel, cleanup_deadline).await;
            return Ok(ShellProbeCommandOutcome::ChannelFailed);
        }
        Err(_) => {
            close_probe_channel(&mut channel, cleanup_deadline).await;
            return Ok(ShellProbeCommandOutcome::TimedOut);
        }
    }

    let mut accepted = false;
    let mut exit_code = None;
    let mut saw_signal = false;
    let mut output = Vec::new();
    let mut total_bytes = 0usize;
    let mut exit_received = false;
    let mut eof_received = false;
    let mut remote_closed = false;
    loop {
        let message = tokio::select! {
            _ = cancel.cancelled() => {
                close_probe_channel(&mut channel, cleanup_deadline).await;
                return Err(AppError::cancelled("SSH shell probe cancelled"));
            }
            result = tokio::time::timeout_at(deadline, channel.wait()) => match result {
                Ok(message) => message,
                Err(_) => {
                    close_probe_channel(&mut channel, cleanup_deadline).await;
                    return Ok(ShellProbeCommandOutcome::TimedOut);
                }
            },
        };
        match message {
            Some(ChannelMsg::Success) => accepted = true,
            Some(ChannelMsg::Failure) => {
                close_probe_channel(&mut channel, cleanup_deadline).await;
                return Ok(ShellProbeCommandOutcome::Rejected);
            }
            Some(ChannelMsg::Data { data }) => {
                total_bytes = total_bytes.saturating_add(data.len());
                if total_bytes > MAX_SHELL_PROBE_OUTPUT_BYTES {
                    close_probe_channel(&mut channel, cleanup_deadline).await;
                    return Ok(ShellProbeCommandOutcome::OutputLimitExceeded);
                }
                output.extend_from_slice(&data);
            }
            Some(ChannelMsg::ExtendedData { data, .. }) => {
                total_bytes = total_bytes.saturating_add(data.len());
                if total_bytes > MAX_SHELL_PROBE_OUTPUT_BYTES {
                    close_probe_channel(&mut channel, cleanup_deadline).await;
                    return Ok(ShellProbeCommandOutcome::OutputLimitExceeded);
                }
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                exit_code = Some(exit_status);
                exit_received = true;
            }
            Some(ChannelMsg::ExitSignal { .. }) => {
                saw_signal = true;
                exit_received = true;
            }
            Some(ChannelMsg::Close) | None => {
                remote_closed = true;
                break;
            }
            Some(ChannelMsg::Eof) => {
                eof_received = true;
            }
            Some(_) => {}
        }
        if accepted && exit_received && eof_received {
            break;
        }
    }
    if !remote_closed {
        close_probe_channel(&mut channel, cleanup_deadline).await;
    }
    if !accepted || !exit_received || exit_code != Some(0) || saw_signal {
        return Ok(ShellProbeCommandOutcome::NonZeroExit);
    }
    Ok(ShellProbeCommandOutcome::Output(output))
}

/// 在探测 deadline 仍有余量时显式关闭临时 channel，避免留下独立 exec 请求。
async fn close_probe_channel(channel: &mut russh::Channel<Msg>, deadline: tokio::time::Instant) {
    let close_deadline = (tokio::time::Instant::now() + SHELL_PROBE_CLOSE_TIMEOUT).min(deadline);
    if tokio::time::Instant::now() < close_deadline {
        let _ = tokio::time::timeout_at(close_deadline, channel.close()).await;
    }
}

/// 只接受完整 stdout 行与随机 nonce 完全相等的标记，忽略 shell 启动脚本的其它输出。
fn output_has_exact_marker(output: &[u8], marker: &str) -> bool {
    output.split(|byte| *byte == b'\n').any(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        line == marker.as_bytes()
    })
}

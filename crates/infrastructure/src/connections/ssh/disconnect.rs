//! SSH 会话优雅断开与绝对截止时间回收逻辑，精确区分本地取消与真实 transport 故障。
//!
//! @author kongweiguang

use std::{
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use kerminal_application::{AppError, AppResult};

use super::{
    CLOSE_OPERATION_TIMEOUT, PendingRusshCleanup, RusshCleanupReservation, RusshPeerSession,
    russh_error, streams::LocalSshTransportCancelled,
};

/// 对已建立的连接链发送显式 disconnect；失败的 session 立即转给服务级 owner 重试。
pub(super) async fn disconnect_sessions(
    sessions: &[Arc<RusshPeerSession>],
    pending_cleanup: &PendingRusshCleanup,
    reservation: &Arc<RusshCleanupReservation>,
    reason: &str,
) -> AppResult<()> {
    let deadline = tokio::time::Instant::now() + CLOSE_OPERATION_TIMEOUT;
    let graceful_deadline = deadline
        .checked_sub(Duration::from_millis(500))
        .unwrap_or(deadline);
    let mut first_error = None;
    for session in sessions.iter().rev() {
        if let Err(error) =
            disconnect_one_session_until(session, reason, graceful_deadline, deadline).await
        {
            first_error.get_or_insert(error);
        }
    }
    pending_cleanup.retain_sessions(sessions, reservation);
    if let Some(error) = first_error {
        Err(error)
    } else {
        Ok(())
    }
}

/// 先取消并等待 Agent 转发，再请求 SSH disconnect 并 join；已取消的 socket 只重试 join。
/// 只有截止时间前仍未 join 的 Handle 才继续持有 transport；连接结束后的错误只作诊断。
///
/// @author kongweiguang
pub(super) async fn disconnect_one_session_until(
    session: &Arc<RusshPeerSession>,
    reason: &str,
    graceful_deadline: tokio::time::Instant,
    hard_deadline: tokio::time::Instant,
) -> AppResult<()> {
    let agent = session
        .agent
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    if let Some(agent) = agent {
        agent.close_until(hard_deadline).await?;
    }
    if session.disconnected.load(Ordering::Acquire) {
        return Ok(());
    }

    let mut handle = match tokio::time::timeout_at(graceful_deadline, session.handle.lock()).await {
        Ok(handle) => handle,
        Err(_) => {
            session.transport_cancel.cancel();
            tokio::time::timeout_at(hard_deadline, session.handle.lock())
                .await
                .map_err(|_| AppError::timeout("SSH session handle lock"))?
        }
    };
    // 另一个 owner 可能在等待 mutex 时已 join task，因此再次检查后不重 poll 已完成 oneshot。
    if session.disconnected.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut first_error = None;
    if !session.transport_cancel.is_cancelled()
        && !session.disconnect_requested.load(Ordering::Acquire)
    {
        match tokio::time::timeout_at(
            graceful_deadline,
            handle.disconnect(russh::Disconnect::ByApplication, reason, ""),
        )
        .await
        {
            Ok(Ok(())) => session.disconnect_requested.store(true, Ordering::Release),
            Ok(Err(error)) => {
                first_error = Some(russh_error("SSH session disconnect request failed", error));
            }
            Err(_) => {
                first_error = Some(AppError::timeout("SSH session disconnect request"));
            }
        }
    }

    let graceful_exit = tokio::time::timeout_at(
        graceful_deadline,
        std::future::poll_fn(|context| Pin::new(&mut *handle).poll(context)),
    )
    .await;
    let exit = match graceful_exit {
        Ok(exit) => Some(exit),
        Err(_) => {
            session.transport_cancel.cancel();
            tokio::time::timeout_at(
                hard_deadline,
                std::future::poll_fn(|context| Pin::new(&mut *handle).poll(context)),
            )
            .await
            .ok()
        }
    };

    if exit.is_some() {
        // 只在 Handle Future 真正完成后置位，避免重试时重复 poll 已完成的 oneshot receiver。
        session.disconnected.store(true, Ordering::Release);
    }
    session_cleanup_result(
        exit,
        session.disconnect_requested.load(Ordering::Acquire),
        session.transport_cancel.is_cancelled(),
        first_error,
    )
}

/// 只有未在截止时间内 join 的会话才仍持有 socket 与 russh task。
///
/// Handle Future 完成即证明会话任务与底层 transport 已经结束，此时无论 join 返回
/// 什么错误都不存在可继续清理的资源；若仍把它报告为失败，插件重启或更新安装会
/// 因为“已关闭资源”被假失败挡住并让用户手动重试。已 join 的异常只保留脱敏诊断。
///
/// @author kongweiguang
pub(super) fn session_cleanup_result(
    exit: Option<Result<(), russh::Error>>,
    disconnect_requested: bool,
    transport_cancelled: bool,
    first_error: Option<AppError>,
) -> AppResult<()> {
    let Some(exit) = exit else {
        return Err(first_error.unwrap_or_else(|| AppError::timeout("SSH session task shutdown")));
    };
    if let Some(error) = first_error {
        tracing::debug!(
            code = error.public_code().as_str(),
            "SSH disconnect request failed before the session task finished"
        );
    }
    if let Err(error) = exit
        && !is_expected_local_disconnect(disconnect_requested, transport_cancelled, &error)
        && !is_confirmed_remote_transport_end(&error)
    {
        let diagnostic = russh_error("SSH session task failed", error);
        tracing::warn!(
            code = diagnostic.public_code().as_str(),
            "SSH session task ended with an error after join; transport resources are released"
        );
    }
    Ok(())
}

/// 只分类 Handle join 后的终止结果；调用方不得用它豁免仍运行的 task、channel writer 或非终止 IO 错误。
///
/// @author kongweiguang
pub(super) fn is_confirmed_remote_transport_end(error: &russh::Error) -> bool {
    match error {
        russh::Error::Disconnect => true,
        russh::Error::IO(error) => {
            !error
                .get_ref()
                .is_some_and(|source| source.is::<LocalSshTransportCancelled>())
                && matches!(
                    error.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::UnexpectedEof
                )
        }
        _ => false,
    }
}

/// 只接受本地已入队 disconnect sentinel 或已取消 socket 的私有 IO source，保留其它已知任务错误。
///
/// @author kongweiguang
pub(super) fn is_expected_local_disconnect(
    disconnect_requested: bool,
    transport_cancelled: bool,
    error: &russh::Error,
) -> bool {
    match error {
        russh::Error::Disconnect => disconnect_requested,
        russh::Error::IO(error) => {
            transport_cancelled
                && error.kind() == io::ErrorKind::ConnectionAborted
                && error
                    .get_ref()
                    .is_some_and(|source| source.is::<LocalSshTransportCancelled>())
        }
        _ => false,
    }
}

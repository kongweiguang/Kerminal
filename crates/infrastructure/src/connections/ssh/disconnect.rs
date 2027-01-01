//! Graceful SSH session disconnect and absolute-deadline reclamation logic, precisely distinguishing local cancellation from real transport failures.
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

/// Sends an explicit disconnect on established connection chains; a failed session is immediately handed to the service-level owner for retry.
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

/// Cancels and awaits Agent forwarding first, then requests SSH disconnect and joins; an already-cancelled socket only retries the join.
/// Only Handles still unjoined before the deadline keep holding the transport; errors after the connection has ended are diagnostic only.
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
    // Another owner may have joined the task while waiting on the mutex, so re-check and never re-poll a completed oneshot.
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
        // Set only after the Handle future truly completes, avoiding re-polling a completed oneshot receiver on retry.
        session.disconnected.store(true, Ordering::Release);
    }
    session_cleanup_result(
        exit,
        session.disconnect_requested.load(Ordering::Acquire),
        session.transport_cancel.is_cancelled(),
        first_error,
    )
}

/// Only sessions not joined within the deadline still hold the socket and russh task.
///
/// Completion of the Handle future proves the session task and underlying transport have ended; whatever error join returns then,
/// no cleanable resource remains. Reporting it as failure anyway would block plugin restarts or update installs with a fake
/// "resource already closed" failure and force manual user retry. Joined exceptions are kept only as redacted diagnostics.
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

/// Classifies only termination results after a Handle join; callers must not use it to excuse still-running tasks, channel writers, or non-terminal IO errors.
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

/// Accepts only the private IO source of a locally enqueued disconnect sentinel or a cancelled socket; other known task errors are preserved.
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

//! SSH remote port-forwarding router: uniformly maintains exact ports, dynamic pending entries, and port quarantine for unknown cancellation outcomes.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex as StdMutex},
};

use kerminal_application::{AppError, AppResult};
use kerminal_domain::connections::SshHostKeyPolicy;
use russh::client::Msg;
use tokio::sync::mpsc;

use super::agent_forward;

const UNKNOWN_DYNAMIC_REMOTE_FORWARD_MESSAGE: &str =
    "此前动态转发建立结果未知，请关闭此连接并重新连接后重试";

/// Distinguishes not-yet-enqueued from unknown outcomes, preventing a cancellation, timeout, or ambiguous reply from being mistaken for the remote never creating the listener.
pub(super) enum RemoteForwardRequestFailure {
    Definitive(AppError),
    Unknown(AppError),
}

/// All routing changes share one lock, avoiding a misdelivery window between port retirement and dynamic pending promotion.
#[derive(Default)]
pub(super) struct ForwardRouter {
    pub(super) state: StdMutex<ForwardRouterState>,
    pub(super) host_key_policy: SshHostKeyPolicy,
    pub(super) agent: Option<Arc<agent_forward::AgentForward>>,
}

/// retired accepts only non-zero u16 ports, at most 65535 entries per peer; unknown cancellation outcomes must not be forgotten early due to capacity policy.
#[derive(Default)]
pub(super) struct ForwardRouterState {
    senders: HashMap<u16, mpsc::Sender<russh::Channel<Msg>>>,
    retired: HashSet<u16>,
    pending: Option<mpsc::Sender<russh::Channel<Msg>>>,
    pending_blocked: bool,
}

impl ForwardRouter {
    /// Rejects duplicate ports and ports with unknown cancellation outcomes, preventing a new listener from hijacking late channels meant for an old listener.
    ///
    /// @author kongweiguang
    pub(super) fn register(
        &self,
        port: u32,
        sender: mpsc::Sender<russh::Channel<Msg>>,
    ) -> AppResult<()> {
        let port = checked_remote_forward_route_port(port)?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.senders.contains_key(&port) || state.retired.contains(&port) {
            return Err(AppError::conflict(
                "SSH remote-forward port is already registered",
            ));
        }
        state.senders.insert(port, sender);
        Ok(())
    }

    /// A dynamically allocated port is unknowable until the server replies, so only one outstanding dynamic request is allowed.
    ///
    /// @author kongweiguang
    pub(super) fn register_pending(
        &self,
        sender: mpsc::Sender<russh::Channel<Msg>>,
    ) -> AppResult<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.pending_blocked {
            return Err(AppError::conflict(UNKNOWN_DYNAMIC_REMOTE_FORWARD_MESSAGE));
        }
        if state.pending.is_some() {
            return Err(AppError::conflict(
                "SSH dynamic remote-forward request is already pending",
            ));
        }
        state.pending = Some(sender);
        Ok(())
    }

    /// Migrates pending entries in the same critical section; a conflict still releases this pending entry, but must not overwrite an old port whose cancellation is unconfirmed.
    ///
    /// @author kongweiguang
    pub(super) fn promote_pending(
        &self,
        port: u32,
        sender: mpsc::Sender<russh::Channel<Msg>>,
    ) -> AppResult<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.pending = None;
        let port = checked_remote_forward_route_port(port)?;
        if state.pending_blocked {
            return Err(AppError::conflict(UNKNOWN_DYNAMIC_REMOTE_FORWARD_MESSAGE));
        }
        if state.senders.contains_key(&port) || state.retired.contains(&port) {
            return Err(AppError::conflict(
                "SSH remote-forward port is already registered",
            ));
        }
        state.senders.insert(port, sender);
        Ok(())
    }

    /// Atomically quarantines the old port before sending cancel; late channels arriving before the ACK must not fall into an unrelated dynamic pending entry.
    ///
    /// @author kongweiguang
    pub(super) fn retire(&self, port: u32) -> AppResult<()> {
        let port = checked_remote_forward_route_port(port)?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.senders.remove(&port);
        state.retired.insert(port);
        Ok(())
    }

    /// Reuse is allowed only after the same peer's receive loop has processed a successful cancel ACK; failures and timeouts keep the quarantine state for retry.
    ///
    /// @author kongweiguang
    pub(super) fn confirm_cancel(&self, port: u16) {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .retired
            .remove(&port);
    }

    /// When the request has definitively failed, only this application is released; previously retired ports or dynamic blocks with unknown outcomes must not be cleared.
    ///
    /// @author kongweiguang
    pub(super) fn remove_request(&self, requested_port: u16) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if requested_port == 0 {
            state.pending = None;
        } else {
            state.senders.remove(&requested_port);
        }
    }

    /// Unknown fixed outcomes keep the port quarantined, unknown dynamic outcomes lock out new dynamic applications; the peer owner remains responsible for final disconnect reclamation.
    ///
    /// @author kongweiguang
    pub(super) fn retain_unknown_request(&self, requested_port: u16) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if requested_port == 0 {
            state.pending = None;
            state.pending_blocked = true;
        } else {
            state.senders.remove(&requested_port);
            state.retired.insert(requested_port);
        }
    }

    /// Once the lease is closed, no further remote-forward channels are accepted.
    ///
    /// @author kongweiguang
    pub(super) fn clear(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.senders.clear();
        state.retired.clear();
        state.pending = None;
        state.pending_blocked = false;
    }

    /// Prefers exact routing, retired ports refuse fallback; other legitimate unknown ports still cover the brief dynamic success-to-promote window.
    ///
    /// @author kongweiguang
    pub(super) fn sender(&self, port: u32) -> Option<mpsc::Sender<russh::Channel<Msg>>> {
        let port = checked_remote_forward_route_port(port).ok()?;
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(sender) = state.senders.get(&port) {
            return Some(sender.clone());
        }
        if state.retired.contains(&port) || state.pending_blocked {
            return None;
        }
        state.pending.clone()
    }
}

/// russh 0.62.5 maps both explicit refusals and malformed success replies to RequestDenied; only SendError proves the request was never enqueued.
///
/// @author kongweiguang
pub(super) fn is_definitive_remote_forward_request_failure(error: &russh::Error) -> bool {
    matches!(error, russh::Error::SendError)
}

/// Routing identity is restricted to valid TCP ports, both rejecting abnormal protocol values and giving the per-peer retired set a fixed upper bound.
///
/// @author kongweiguang
pub(super) fn checked_remote_forward_route_port(port: u32) -> AppResult<u16> {
    u16::try_from(port)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| AppError::invalid("SSH remote-forward route port is invalid"))
}

/// Converts the Russh/RFC reply into a listener port; an empty reply to a fixed request means the originally requested port was bound.
pub(super) fn effective_remote_forward_port(
    requested_port: u16,
    returned_port: u32,
) -> AppResult<u16> {
    let effective_port = if requested_port == 0 {
        returned_port
    } else if returned_port == 0 || returned_port == u32::from(requested_port) {
        u32::from(requested_port)
    } else {
        return Err(AppError::infrastructure(
            "SSH server returned a different remote-forward port",
        ));
    };
    if effective_port == 0 || effective_port > u32::from(u16::MAX) {
        return Err(AppError::infrastructure(
            "SSH server returned an invalid remote-forward port",
        ));
    }
    u16::try_from(effective_port)
        .map_err(|_| AppError::infrastructure("SSH server returned an invalid remote-forward port"))
}

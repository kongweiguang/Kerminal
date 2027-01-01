//! Temporary external SSH authentication responses and password attempts are processed within the same pane. Targets or credentials are not persisted.
//!
//! @author kongweiguang

use gpui_kit::{Context, SharedString, Window};
use kerminal_application::{PublicErrorCode, platform::external_launch::ExternalRoutedTarget};
use kerminal_domain::{
    identity::{HostId, PaneId},
    sessions::SessionTarget,
};

use super::{
    CenterPanel, RootView, WorkspaceTerminalOpenKind, terminal_open::WorkspaceTerminalOpenRequest,
    workspace_runtime::RuntimePanePhase,
};

/// Only the first connection or attempts by users to submit passwords will be considered valid. Reconnects without such attempts will not be recognized as valid connections.
pub(super) struct ExternalSshAttempt {
    pub(super) target: ExternalRoutedTarget,
    pub(super) generation: u64,
}

/// The password prompt only requires freezing the target identity and generation. Secrets and leases are managed by the existing ConnectionsPanel.
pub(super) struct ExternalPasswordRetryTicket {
    host_id: HostId,
    pane_id: PaneId,
    generation: u64,
}

impl RootView {
    /// Explicit cancellation only invalidates the retry tickets of the same temporary host; connection preparation after password submission is not considered a cancellation signal.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_external_password_retry(&mut self, host_id: &HostId) {
        if self
            .pending_external_password_retry
            .as_ref()
            .is_some_and(|ticket| &ticket.host_id == host_id)
        {
            self.pending_external_password_retry = None;
        }
    }

    /// Password input is only provided when attempts at authentication fail and resources are recovered from the system. Other failures remain in their original categories, and will be retried later.
    ///
    /// @author kongweiguang
    pub(super) fn offer_external_password_retry(
        &mut self,
        pane_id: &PaneId,
        generation: u64,
        code: PublicErrorCode,
        cleanup_pending: bool,
        cx: &mut Context<Self>,
    ) {
        if !self
            .external_ssh_attempts
            .get(pane_id)
            .is_some_and(|attempt| attempt.generation == generation)
        {
            return;
        }
        let Some(attempt) = self.external_ssh_attempts.remove(pane_id) else {
            return;
        };
        if !should_offer_password_retry(
            code,
            cleanup_pending,
            attempt.target.password_retry_available,
            self.host_shutdown_requested,
        ) {
            return;
        }
        let Some(panel) = self.connections_panel.clone() else {
            return;
        };
        if panel.read(cx).root_confirmation_active() {
            self.external_ssh_attempts.insert(pane_id.clone(), attempt);
            if !self
                .pending_external_password_offers
                .contains(&(pane_id.clone(), generation))
            {
                self.pending_external_password_offers
                    .push_back((pane_id.clone(), generation));
            }
            self.status = Some(crate::locale::text(
                "外部 SSH 认证失败；完成当前提示后将继续请求此连接的密码。",
                "External SSH authentication failed. The password prompt will continue after the current prompt.",
            ));
            return;
        }
        let ticket = ExternalPasswordRetryTicket {
            host_id: attempt.target.host_id().clone(),
            pane_id: pane_id.clone(),
            generation,
        };
        let accepted = panel.update(cx, |panel, cx| {
            panel.request_external_password_retry(attempt.target.clone(), cx)
        });
        if accepted {
            self.pending_external_password_retry = Some(ticket);
        }
    }

    /// If multiple external connections fail, the existing mode will be used in a serial manner. The old panel will be closed, and any pending tasks will be released accordingly.
    ///
    /// @author kongweiguang
    pub(super) fn resume_queued_external_password_offer(&mut self, cx: &mut Context<Self>) {
        if self.host_shutdown_requested
            || self
                .connections_panel
                .as_ref()
                .is_none_or(|panel| panel.read(cx).root_confirmation_active())
        {
            return;
        }
        while let Some((pane_id, generation)) = self.pending_external_password_offers.pop_front() {
            if self.workspace_restore_is_current(&pane_id, generation)
                && self.workspace_runtime.pane(&pane_id).is_some_and(|pane| {
                    pane.phase == RuntimePanePhase::RestoreFailed && pane.session_id.is_none()
                })
            {
                self.offer_external_password_retry(
                    &pane_id,
                    generation,
                    PublicErrorCode::AuthenticationFailed,
                    false,
                    cx,
                );
                break;
            }
            if self
                .external_ssh_attempts
                .get(&pane_id)
                .is_some_and(|attempt| attempt.generation == generation)
            {
                self.external_ssh_attempts.remove(&pane_id);
            }
        }
    }

    /// After submitting the password, only the originally failed pane will be retried. If the original pane is closed, reconnection occurs, or a replacement is made, the receipt will be displayed as canceled. No other targets will be created.
    ///
    /// @author kongweiguang
    pub(super) fn resume_external_password_retry(
        &mut self,
        target: &ExternalRoutedTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let ticket = self.pending_external_password_retry.as_ref()?;
        if &ticket.host_id != target.host_id() {
            return None;
        }
        let ticket = self.pending_external_password_retry.take()?;
        let current = self.workspace_restore_is_current(&ticket.pane_id, ticket.generation)
            && !self.host_shutdown_requested;
        let pane = self.workspace_runtime.pane(&ticket.pane_id).filter(|pane| {
            current
                && pane.phase == RuntimePanePhase::RestoreFailed
                && pane.session_id.is_none()
                && pane.transient
                && matches!(pane.target.as_ref(), Some(SessionTarget::Ssh(ssh)) if ssh.host_id == ticket.host_id)
        });
        let Some((tab_id, size, session_target)) =
            pane.and_then(|pane| Some((pane.tab_id.clone(), pane.size, pane.target.clone()?)))
        else {
            self.status = Some(crate::locale::text(
                "原外部终端已关闭或状态已变化，本次密码重试已取消。",
                "The original external terminal was closed or changed. This password retry was cancelled.",
            ));
            cx.notify();
            return Some(true);
        };
        let lease = match target.lease.retain() {
            Ok(lease) => lease,
            Err(error) => {
                self.status = Some(SharedString::from(error.public_message()));
                cx.notify();
                return Some(true);
            }
        };
        let (generation, cancellation) = self.begin_workspace_restore(&ticket.pane_id);
        // The current ticket can only come from the fallback version that has been verified and directly connected to the SSH agent. Recovering the internal prompt status does not mean that automatic connection is allowed.
        let mut retry_target = target.clone();
        retry_target.password_retry_available = true;
        self.external_ssh_attempts.insert(
            ticket.pane_id.clone(),
            ExternalSshAttempt {
                target: retry_target,
                generation,
            },
        );
        let result = self.open_workspace_terminal_pane(
            WorkspaceTerminalOpenRequest {
                tab_id,
                pane_id: ticket.pane_id.clone(),
                kind: WorkspaceTerminalOpenKind::Direct(session_target),
                size,
                lease: Some(lease),
                transient: true,
                generation,
                cancellation,
            },
            cx,
        );
        if let Err(error) = result {
            self.external_ssh_attempts.remove(&ticket.pane_id);
            self.status = Some(error);
        } else {
            self.set_center_panel(CenterPanel::Terminal, window, cx);
        }
        cx.notify();
        Some(true)
    }
}

/// The decision to request interaction is based on the stability of the error code. Network failures, incomplete cleanup processes, and the presence of explicit private keys cannot be used to implicitly change the authentication method.
///
/// @author kongweiguang
fn should_offer_password_retry(
    code: PublicErrorCode,
    cleanup_pending: bool,
    retry_available: bool,
    stopping: bool,
) -> bool {
    code == PublicErrorCode::AuthenticationFailed
        && !cleanup_pending
        && retry_available
        && !stopping
}

#[cfg(test)]
#[path = "../../tests/unit/root_external_auth.rs"]
pub(in crate::root) mod tests;

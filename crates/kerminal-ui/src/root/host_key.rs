//! The strict SSH fingerprint verification mechanism ensures that the original handshake identity is retained. Only those keys that are unknown during the first attempt can be retried after being recorded in the atomic record.
//!
//! @author kongweiguang

use gpui_kit::{AppContext as _, Context, Window};
use kerminal_application::{AppError, connections::UnknownHostKey};
use kerminal_domain::{
    identity::{PaneId, TabId},
    sessions::{SessionTarget, SshSessionTarget},
};

use super::{
    RootView, RuntimePanePhase, TerminalTargetRequest, workspace_render::WorkspaceRenderEvent,
};
use crate::features::connections::host_key_dialog::{
    HostKeyChallenge, HostKeyChallengeKind, HostKeyDecision, open_host_key_dialog,
    record_and_verify_unknown_host_key,
};

pub(super) use crate::features::connections::host_key_dialog::{
    HostKeyIssue, host_key_issue_from_error as issue_from_error,
};

/// Only combinations of unknown keys and explicit trust can be used for writing data; changes to the key will still be rejected, regardless of any callback mechanisms.
///
/// @author kongweiguang
fn trusted_unknown(issue: &HostKeyIssue, decision: HostKeyDecision) -> Option<&UnknownHostKey> {
    match (issue, decision) {
        (HostKeyIssue::Unknown(issue), HostKeyDecision::TrustAndContinue) => Some(issue),
        _ => None,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_host_key_wp3b.rs"]
mod tests;

/// The pane that initiates the connection and the actual SSH target are fixed. Trust confirmation cannot be transferred to the subsequently selected session.
#[derive(Clone)]
pub(super) struct HostKeyRetry {
    pub tab_id: TabId,
    pub pane_id: PaneId,
    pub generation: u64,
    pub target: SshSessionTarget,
    pub new_tab: bool,
    pub lease: Option<kerminal_application::platform::external_launch::ExternalTargetLease>,
    pub reconnect_binding: Option<kerminal_application::sessions::UiSessionBinding>,
}

/// Both terminal and file reading use the same validation, atomic addition, and strict read-back mechanisms. Only they each determine the target validity period and continuation actions.
pub(super) trait HostKeyRetryTarget: Clone + 'static {
    /// It is necessary to verify the identity of the initiator before reading-back, as well as after writing and before reading-back.
    fn is_current(&self, root: &RootView, cx: &Context<RootView>) -> bool;
    /// The original request will only be consumed after the original public key has been strictly read-back.
    fn resume(self, root: &mut RootView, window: &mut Window, cx: &mut Context<RootView>);
}

impl HostKeyRetryTarget for HostKeyRetry {
    /// When reconnection is made, both the initial opening and subsequent uses will utilize their respective original workspace generations and gate access controls.
    fn is_current(&self, root: &RootView, _: &Context<RootView>) -> bool {
        host_key_retry_is_current(root, self)
    }

    /// Restore the fixed pane or new tags that couldn’t be created originally. The targets are those requested by the challenge initiators.
    fn resume(self, root: &mut RootView, window: &mut Window, cx: &mut Context<RootView>) {
        if let Some(binding) = self.reconnect_binding {
            root.resume_reconnect_after_host_trust(self.tab_id, self.pane_id, binding, window, cx);
        } else if root.workspace_runtime.pane(&self.pane_id).is_some() {
            root.handle_workspace_render_event(
                WorkspaceRenderEvent::RetryPane {
                    tab_id: self.tab_id,
                    pane_id: self.pane_id,
                },
                window,
                cx,
            );
        } else if self.new_tab {
            root.create_terminal_for_target(
                TerminalTargetRequest::RetryHost {
                    host_id: self.target.host_id.clone(),
                    target: SessionTarget::Ssh(self.target),
                    lease: self.lease,
                },
                window,
                cx,
            );
        }
    }
}

impl RootView {
    /// Changed keys are only displayed as rejected. For keys that are unknown, the confirmation callback contains the entire public key used during the handshake.
    ///
    /// @author kongweiguang
    pub(super) fn present_host_key_issue(
        &mut self,
        issue: HostKeyIssue,
        retry: impl HostKeyRetryTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !retry.is_current(self, cx) {
            return;
        }
        self.host_key_generation = self.host_key_generation.wrapping_add(1).max(1);
        let generation = self.host_key_generation;
        let (endpoint, identity, kind) = match &issue {
            HostKeyIssue::Unknown(key) => {
                (&key.endpoint, &key.identity, HostKeyChallengeKind::Unknown)
            }
            HostKeyIssue::Changed(key) => {
                self.status = Some(crate::locale::text(
                    "主机密钥已变化，已拒绝连接。",
                    "The host key changed. The connection was refused.",
                ));
                cx.notify();
                (&key.endpoint, &key.identity, HostKeyChallengeKind::Changed)
            }
        };
        let challenge = HostKeyChallenge {
            host: endpoint.host.clone(),
            port: endpoint.port,
            algorithm: identity.algorithm.clone(),
            fingerprint_sha256: identity.fingerprint_sha256.clone(),
            kind,
        };
        let root = cx.entity().downgrade();
        open_host_key_dialog(challenge, window, cx, move |decision, window, app| {
            let Some(root) = root.upgrade() else {
                return;
            };
            root.update(app, |root, cx| {
                if root.host_key_generation != generation {
                    return;
                }
                if let Some(issue) = trusted_unknown(&issue, decision) {
                    root.trust_host_key(issue.clone(), retry.clone(), generation, window, cx);
                } else {
                    root.host_key_generation = root.host_key_generation.wrapping_add(1).max(1);
                }
            });
        });
    }

    /// After explicit confirmation, atomic write operations are performed, followed by strict read-back. Then, the existing retry gate on the same pane is used again.
    ///
    /// @author kongweiguang
    fn trust_host_key(
        &mut self,
        issue: UnknownHostKey,
        retry: impl HostKeyRetryTarget,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(known_hosts) = self.services.known_hosts.clone() else {
            self.status = Some(crate::locale::text(
                "主机指纹存储不可用，连接未继续。",
                "Known-hosts storage is unavailable; the connection was not resumed.",
            ));
            cx.notify();
            return;
        };
        if !retry.is_current(self, cx) {
            self.status = Some(crate::locale::text(
                "连接目标已变化，指纹未写入。",
                "The connection target changed; the host key was not stored.",
            ));
            cx.notify();
            return;
        }
        let executor = self.services.executor.clone();
        let window_handle = window.window_handle();
        cx.spawn(async move |root, cx| {
            let result = executor
                .run(move |cancel| async move {
                    if cancel.is_cancelled() {
                        return Err(AppError::cancelled("主机指纹确认已取消"));
                    }
                    record_and_verify_unknown_host_key(known_hosts.as_ref(), &issue).await
                })
                .await;
            let _ = cx.update_window(window_handle, |_, window, app| {
                let _ = root.update(app, |root, cx| {
                    if root.host_key_generation != generation { return; }
                    if !retry.is_current(root, cx) {
                        root.status = Some(match &result {
                            Ok(()) => crate::locale::text("指纹已保存，但连接目标已变化，未继续连接。", "The host key was stored, but the connection target changed and was not resumed."),
                            Err(error) => error.public_message().to_owned().into(),
                        });
                        cx.notify();
                        return;
                    }
                    root.host_key_generation = root.host_key_generation.wrapping_add(1).max(1);
                    match result {
                        Ok(()) => retry.resume(root, window, cx),
                        Err(error) => {
                            root.status = Some(error.public_message().to_owned().into());
                            cx.notify();
                        }
                    }
                });
            });
        })
        .detach();
    }
}

/// The surviving generation must still be in the same failed generation; the new tag created through rollback can only be connected if the target has not been recreated yet.
///
/// @author kongweiguang
fn host_key_retry_is_current(root: &RootView, retry: &HostKeyRetry) -> bool {
    if root.host_shutdown_requested
        || root.pending_quit_intent.is_some()
        || root.quit_ready_intent.is_some()
    {
        return false;
    }
    match root.workspace_runtime.pane(&retry.pane_id) {
        Some(pane) if retry.reconnect_binding.is_some() => {
            let Some(binding) = retry.reconnect_binding.as_ref() else {
                return false;
            };
            pane.tab_id == retry.tab_id
                && pane.phase == RuntimePanePhase::Ready
                && pane.session_id.as_ref() == Some(&binding.session_id)
                && pane.target.as_ref() == Some(&SessionTarget::Ssh(retry.target.clone()))
                && root
                    .terminal_view_bindings
                    .get(&binding.session_id)
                    .is_none_or(|current| current == binding)
        }
        Some(pane) => {
            pane.tab_id == retry.tab_id
                && pane.phase == RuntimePanePhase::RestoreFailed
                && root.workspace_restore_generations.get(&retry.pane_id) == Some(&retry.generation)
        }
        None => retry.new_tab && !root.is_creating_session,
    }
}

//! 严格 SSH 指纹挑战保留原握手身份，只有首次未知密钥可经原子记录后重试。
//!
//! @author kongweiguang

use gpui_kit::{AppContext as _, Context, Window};
use kerminal_application::{
    AppError,
    connections::{ChangedHostKey, HostKeyStatus, UnknownHostKey},
};
use kerminal_domain::{
    identity::{PaneId, TabId},
    sessions::{SessionTarget, SshSessionTarget},
};

use super::{
    RootView, RuntimePanePhase, TerminalTargetRequest, workspace_render::WorkspaceRenderEvent,
};
use crate::features::connections::host_key_dialog::{
    HostKeyChallenge, HostKeyChallengeKind, HostKeyDecision, open_host_key_dialog,
};

#[derive(Clone, Debug)]
pub(super) enum HostKeyIssue {
    Unknown(UnknownHostKey),
    Changed(ChangedHostKey),
}

/// 错误链只按类型提取挑战，不能根据公开文案或地址推测密钥。
///
/// @author kongweiguang
pub(super) fn issue_from_error(error: &AppError) -> Option<HostKeyIssue> {
    if error.public_code() == kerminal_application::PublicErrorCode::Cancelled {
        return None;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if let Some(issue) = current.downcast_ref::<UnknownHostKey>() {
            return Some(HostKeyIssue::Unknown(issue.clone()));
        }
        if let Some(issue) = current.downcast_ref::<ChangedHostKey>() {
            return Some(HostKeyIssue::Changed(issue.clone()));
        }
        source = current.source();
    }
    None
}

/// 只有未知密钥和显式信任组合才可写入；变化密钥无论回调如何都保持拒绝。
///
/// @author kongweiguang
fn trusted_unknown(issue: &HostKeyIssue, decision: HostKeyDecision) -> Option<&UnknownHostKey> {
    match (issue, decision) {
        (HostKeyIssue::Unknown(issue), HostKeyDecision::TrustAndContinue) => Some(issue),
        _ => None,
    }
}

/// 安全新增后严格回读；提交结果未知时也先回读，不能盲目重试或将变化密钥当作信任成功。
///
/// @author kongweiguang
async fn record_and_verify(
    known_hosts: &dyn kerminal_application::connections::KnownHostsRepository,
    issue: &UnknownHostKey,
) -> kerminal_application::AppResult<()> {
    let write = known_hosts
        .record_unknown(&issue.endpoint, &issue.identity)
        .await;
    if let Err(error) = &write
        && error.public_code() != kerminal_application::PublicErrorCode::OutcomeUnknown
    {
        return Err(error.clone());
    }
    match known_hosts
        .inspect_strict(&issue.endpoint, &issue.identity)
        .await
    {
        Ok(HostKeyStatus::Known) => Ok(()),
        Ok(HostKeyStatus::Unknown | HostKeyStatus::Changed { .. }) => Err(write
            .err()
            .unwrap_or_else(|| AppError::conflict("主机指纹回读不一致，连接未继续"))),
        Err(error) => Err(write.err().unwrap_or(error)),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_host_key_wp3b.rs"]
mod tests;

/// 固定发起连接的 pane 及真实 SSH target，信任确认不能转投后来选择的会话。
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

impl RootView {
    /// 变化密钥只展示拒绝；未知密钥的确认回调持有同一次握手的完整公钥。
    ///
    /// @author kongweiguang
    pub(super) fn present_host_key_issue(
        &mut self,
        issue: HostKeyIssue,
        retry: HostKeyRetry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !host_key_retry_is_current(self, &retry) {
            return;
        }
        self.host_key_generation = self.host_key_generation.wrapping_add(1).max(1);
        let generation = self.host_key_generation;
        let challenge = match &issue {
            HostKeyIssue::Unknown(issue) => HostKeyChallenge {
                host: issue.endpoint.host.clone(),
                port: issue.endpoint.port,
                algorithm: issue.identity.algorithm.clone(),
                fingerprint_sha256: issue.identity.fingerprint_sha256.clone(),
                kind: HostKeyChallengeKind::Unknown,
            },
            HostKeyIssue::Changed(issue) => HostKeyChallenge {
                host: issue.endpoint.host.clone(),
                port: issue.endpoint.port,
                algorithm: issue.identity.algorithm.clone(),
                fingerprint_sha256: issue.identity.fingerprint_sha256.clone(),
                kind: HostKeyChallengeKind::Changed,
            },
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

    /// 显式确认后先原子写入并严格回读，再回到同一 pane 的现有重试门禁。
    ///
    /// @author kongweiguang
    fn trust_host_key(
        &mut self,
        issue: UnknownHostKey,
        retry: HostKeyRetry,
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
        if !host_key_retry_is_current(self, &retry) {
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
                    record_and_verify(known_hosts.as_ref(), &issue).await
                })
                .await;
            let _ = cx.update_window(window_handle, |_, window, app| {
                let _ = root.update(app, |root, cx| {
                    if root.host_key_generation != generation { return; }
                    if !host_key_retry_is_current(root, &retry) {
                        root.status = Some(match &result {
                            Ok(()) => crate::locale::text("指纹已保存，但连接目标已变化，未继续连接。", "The host key was stored, but the connection target changed and was not resumed."),
                            Err(error) => error.public_message().to_owned().into(),
                        });
                        cx.notify();
                        return;
                    }
                    root.host_key_generation = root.host_key_generation.wrapping_add(1).max(1);
                    match result {
                        Ok(()) if retry.reconnect_binding.is_some() => {
                            if let Some(binding) = retry.reconnect_binding {
                                root.resume_reconnect_after_host_trust(
                                    retry.tab_id,
                                    retry.pane_id,
                                    binding,
                                    window,
                                    cx,
                                );
                            }
                        }
                        Ok(()) if root.workspace_runtime.pane(&retry.pane_id).is_some() => root
                            .handle_workspace_render_event(
                                WorkspaceRenderEvent::RetryPane {
                                    tab_id: retry.tab_id,
                                    pane_id: retry.pane_id,
                                },
                                window,
                                cx,
                            ),
                        Ok(()) if retry.new_tab => root.create_terminal_for_target(
                            TerminalTargetRequest::RetryHost {
                                host_id: retry.target.host_id.clone(),
                                target: SessionTarget::Ssh(retry.target),
                                lease: retry.lease,
                            },
                            window,
                            cx,
                        ),
                        Ok(()) => {}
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

/// 存活 pane 必须仍处于同一失败代次；回滚的新标签只在目标尚未重新创建时允许续接。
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

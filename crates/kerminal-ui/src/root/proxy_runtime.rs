//! The Root orchestration boundary between the SOCKS proxy panel and use cases of applications.
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use gpui_kit::{Context, Entity, EntityId};
use kerminal_application::{
    AppError,
    operations::{
        CurrentTerminalProxyRequest, FutureProxyApplyRequest, FutureProxyApplyState,
        FutureProxyAttemptResult, FutureProxyRetryIntent, TerminalProxyApplication,
        TerminalProxyApplyOutcome, TerminalProxyApplyResult, TerminalProxyReconcileOutcome,
        TerminalProxyReconcileResult, TerminalProxyUnavailableReason,
    },
    sessions::{
        TerminalCommandAvailability, TerminalCommandContext, TerminalCommandUnavailableReason,
        UiSessionBinding,
    },
};
use kerminal_domain::{
    connections::RemoteShellDialect,
    identity::{HostId, SessionId},
    sessions::{SessionLifecycle, SessionOwner, SessionTarget},
};
use tokio_util::sync::CancellationToken;

use crate::features::operations::proxy_panel::{
    ProxyApplicationPanel, ProxyCurrentApplication, ProxyCurrentAvailability, ProxyCurrentSession,
    ProxyFutureProjection, ProxyHistoryResult, ProxyOperationStatus, ProxyPanelEvent,
    ProxyReviewScript, ProxyUnavailableReason, proxy_status_error,
};

use super::{RootView, workspace_runtime::RuntimePanePhase};

/// It also binds the workspace pane, target host, selected forwarding, and session owner together, ensuring that the results are not transferred to a new focus.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ProxyCurrentScope {
    selected_host_id: Option<HostId>,
    host_id: HostId,
    forward_id: Option<String>,
    session_id: SessionId,
    owner: SessionOwner,
}

/// The UI projection and the original ID are constructed from the same read-back, thereby avoiding the need to include credentials or recovery intentions in the public terminal DTO.
#[derive(Clone, Debug)]
struct ProxyCurrentReadback {
    session: ProxyCurrentSession,
    recovery_forward_id: Option<String>,
}

/// It can remember the cancel operation even when the application executor has not yet issued a token, thereby avoiding the situation where old tasks continue to perform remote detection after panes are quickly switched.
#[derive(Clone, Default)]
struct CancellationSlot {
    state: Arc<Mutex<CancellationState>>,
}

#[derive(Default)]
struct CancellationState {
    cancelled: bool,
    token: Option<CancellationToken>,
}

/// The same panel can handle up to three types of operations: reading data from the current state, reading data based on future strategies, and several operations with request IDs.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum ProxyTaskKey {
    CurrentRead(EntityId),
    FutureRead(EntityId),
    InitialReady(SessionId),
    PanelRequest(EntityId, u64),
}

/// Asynchronous task responses are associated with both a key and a generation number. Old requests cannot override the pending status of new requests.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ProxyTaskTicket {
    key: ProxyTaskKey,
    generation: u64,
}

struct ActiveProxyTask {
    generation: u64,
    scope: Option<ProxyCurrentScope>,
    cancellation: Option<CancellationSlot>,
}

/// The read-back of the shell on the same terminal is held by one task, and the panel only registers the respective target snapshots.
struct SharedCurrentRead {
    ticket: ProxyTaskTicket,
    scope: ProxyCurrentScope,
    cancellation: CancellationSlot,
    waiters: std::collections::HashMap<EntityId, ProxyCurrentScope>,
}

/// Root holds the responsibilities for asynchronous acknowledgment generation and collaborative
/// cancellation. It does not create any additional proxies or terminal services. The security
/// results of the initial SSH policy are retained, along with the opaque one-time retry
/// authorization.
pub(super) struct InitialProxyNotice {
    pub(super) binding: UiSessionBinding,
    pub(super) message: gpui_kit::SharedString,
    pub(super) retry_intent: Option<FutureProxyRetryIntent>,
    pub(super) retrying: bool,
}

#[derive(Default)]
pub(super) struct ProxyRuntime {
    next_generation: u64,
    active: std::collections::HashMap<ProxyTaskKey, ActiveProxyTask>,
    current_read: Option<SharedCurrentRead>,
}

impl CancellationSlot {
    /// Cancel the token issued by the executor. If the user has already canceled it, the token will be cancelled immediately before entering the application use case.
    fn install(&self, token: CancellationToken) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.cancelled {
            token.cancel();
        } else {
            state.token = Some(token);
        }
    }

    /// Cancel the record and wake up the current application task; after submission, the result will still be held by the original task, and all necessary readbacks will be completed.
    fn cancel(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.cancelled = true;
        if let Some(token) = state.token.as_ref() {
            token.cancel();
        }
    }

    /// Read the user's cancellation intention to distinguish between explicit cancellations and general application errors.
    fn is_cancelled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancelled
    }
}

impl ProxyRuntime {
    /// Cancel any previous reads related to the new task before registration, and ensure that the late receipts fail the generation check.
    fn begin(
        &mut self,
        key: ProxyTaskKey,
        scope: Option<ProxyCurrentScope>,
        cancellation: Option<CancellationSlot>,
    ) -> ProxyTaskTicket {
        if let Some(previous) = self.active.remove(&key)
            && let Some(cancellation) = previous.cancellation
        {
            cancellation.cancel();
        }
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        self.active.insert(
            key.clone(),
            ActiveProxyTask {
                generation,
                scope,
                cancellation,
            },
        );
        ProxyTaskTicket { key, generation }
    }

    /// Determine whether the initial Ready policy for the same session is still in progress, and prevent duplicate ACKs from being sent simultaneously.
    fn is_active(&self, key: &ProxyTaskKey) -> bool {
        self.active.contains_key(key)
    }

    /// It only accepts asynchronous results that still correspond to the latest key and generation.
    fn is_current(&self, ticket: &ProxyTaskTicket) -> bool {
        self.active
            .get(&ticket.key)
            .is_some_and(|active| active.generation == ticket.generation)
    }

    /// Complete this round of tasks and release the cancel slot to prevent the state map from growing with historical operations.
    fn finish(&mut self, ticket: &ProxyTaskTicket) {
        if self.is_current(ticket) {
            self.active.remove(&ticket.key);
        }
    }

    /// Users can cancel the request only to stop the collaboration; tasks remain registered, allowing the original owner to still receive the final confirmation and readback.
    fn cancel_panel_request(&self, panel_id: EntityId, request_id: u64) {
        if let Some(cancellation) = self
            .active
            .get(&ProxyTaskKey::PanelRequest(panel_id, request_id))
            .and_then(|active| active.cancellation.as_ref())
        {
            cancellation.cancel();
        }
    }

    /// Old read observers associated with the panel have been removed. The submitted operations are still recorded in the ticket system, awaiting actual confirmation.
    ///
    /// @author kongweiguang
    fn cancel_stale_current(&mut self, panel_id: EntityId, scope: Option<&ProxyCurrentScope>) {
        if let Some(read) = self.current_read.as_mut() {
            read.waiters.remove(&panel_id);
        }
        let stale_keys = self
            .active
            .iter()
            .filter(|(key, active)| {
                matches!(key, ProxyTaskKey::PanelRequest(id, _) if *id == panel_id)
                    && active.scope.is_some()
                    && active.scope.as_ref() != scope
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in stale_keys {
            if let Some(cancellation) = self
                .active
                .get(&key)
                .and_then(|active| active.cancellation.as_ref())
            {
                // Keep the in-transit operation tickets. Even after cancellation, the final receipt still needs to be consumed, and the panel’s busy status should be released.
                cancellation.cancel();
            }
        }
    }

    /// Only one proxy operation is allowed per terminal. The choice of host or forwarding method in the panel cannot change the shell’s mutual exclusion boundaries.
    ///
    /// @author kongweiguang
    fn has_current_operation(&self, scope: &ProxyCurrentScope) -> bool {
        self.active.iter().any(|(key, active)| {
            (matches!(key, ProxyTaskKey::PanelRequest(_, _))
                && active
                    .scope
                    .as_ref()
                    .is_some_and(|other| same_proxy_terminal(other, scope))
                && active.cancellation.is_some())
                || matches!(key, ProxyTaskKey::InitialReady(id) if id == &scope.session_id)
        })
    }

    /// Rejected expired menu events during the reading process, preventing users from interfering with the ongoing verification process.
    ///
    /// @author kongweiguang
    fn has_current_read(&self, scope: &ProxyCurrentScope) -> bool {
        self.current_read
            .as_ref()
            .is_some_and(|read| same_proxy_terminal(&read.scope, scope))
    }

    /// Read-back from the same terminal; selecting different panels will not trigger conflicts with other shell probes.
    ///
    /// @author kongweiguang
    fn begin_or_join_current_read(
        &mut self,
        panel_id: EntityId,
        scope: ProxyCurrentScope,
    ) -> Option<(ProxyTaskTicket, CancellationSlot)> {
        if let Some(read) = self.current_read.as_mut()
            && same_proxy_terminal(&read.scope, &scope)
        {
            read.waiters.insert(panel_id, scope);
            return None;
        }
        if let Some(read) = self.current_read.take() {
            read.cancellation.cancel();
            self.finish(&read.ticket);
        }
        let cancellation = CancellationSlot::default();
        let ticket = self.begin(
            ProxyTaskKey::CurrentRead(panel_id),
            Some(scope.clone()),
            Some(cancellation.clone()),
        );
        self.current_read = Some(SharedCurrentRead {
            ticket: ticket.clone(),
            scope: scope.clone(),
            cancellation: cancellation.clone(),
            waiters: [(panel_id, scope)].into_iter().collect(),
        });
        Some((ticket, cancellation))
    }

    /// If there is no panel needed, cancel the probe when the original target is available; keep the batch until the cleanup is completed. Reentrancy will not conflict with old leases.
    ///
    /// @author kongweiguang
    fn cancel_unobserved_current_read(&self) {
        if let Some(read) = self.current_read.as_ref()
            && read.waiters.is_empty()
        {
            read.cancellation.cancel();
        }
    }

    /// Only the results of the current batch can be distributed. Tasks that have expired cannot be used to assign new targets.
    ///
    /// @author kongweiguang
    fn finish_current_read(&mut self, ticket: &ProxyTaskTicket) -> Option<SharedCurrentRead> {
        if !self
            .current_read
            .as_ref()
            .is_some_and(|read| read.ticket == *ticket)
        {
            return None;
        }
        let read = self.current_read.take();
        self.finish(ticket);
        read
    }

    /// Stop reading future policies when no readable hosts are available. Any ongoing non-canceled CAS operations will still wait for a clear outcome.
    fn cancel_future_read(&mut self, panel_id: EntityId) {
        if let Some(active) = self.active.remove(&ProxyTaskKey::FutureRead(panel_id))
            && let Some(cancellation) = active.cancellation
        {
            cancellation.cancel();
        }
    }
}

/// Whether reading and operating resources are allowed depends on the actual session owner, and is not affected by the choices made by each panel.
///
/// @author kongweiguang
fn same_proxy_terminal(left: &ProxyCurrentScope, right: &ProxyCurrentScope) -> bool {
    left.session_id == right.session_id && left.owner == right.owner
}

/// Only services that belong to the same UI owner and are currently running can be used to preserve the state of the projection before it is refreshed. Any services that are unknown or have stopped functioning will cease to work immediately.
///
/// @author kongweiguang
fn trusted_proxy_refresh_binding(
    scope: &ProxyCurrentScope,
    observation: Option<(UiSessionBinding, SessionLifecycle)>,
) -> Option<UiSessionBinding> {
    let (binding, lifecycle) = observation?;
    (lifecycle == SessionLifecycle::Running
        && binding.session_id == scope.session_id
        && binding.owner == scope.owner)
        .then_some(binding)
}

/// Allowing rejections that have been verified by use cases when there is no service observation for the first time; prohibiting re-transmission of old results during reconnection or when new results are available.
///
/// @author kongweiguang
fn proxy_readback_matches_observation(
    binding: &UiSessionBinding,
    observation: Option<(UiSessionBinding, SessionLifecycle)>,
    reconnecting: bool,
) -> bool {
    !reconnecting
        && observation.is_none_or(|(observed, lifecycle)| {
            lifecycle == SessionLifecycle::Running && observed == *binding
        })
}

impl Drop for ProxyRuntime {
    /// When Root exits, the collaboration cancels the current state and script reading. Future policies that have been submitted will not be canceled during execution.
    fn drop(&mut self) {
        for active in self.active.values() {
            if let Some(cancellation) = active.cancellation.as_ref() {
                cancellation.cancel();
            }
        }
    }
}

/// The actual UI owner is determined by the controller’s active tab/focused pane. Agents and backend sessions are not considered as potential targets for manipulation.
fn active_ui_ssh_target(root: &RootView) -> Option<(HostId, SessionId, SessionOwner)> {
    let snapshot = root.workspace_controller.as_ref()?.snapshot();
    let tab_id = snapshot.active_tab_id.as_ref()?;
    let layout =
        snapshot.terminal_tabs.iter().find_map(|tab| match tab {
            kerminal_application::workspace::WorkspaceSessionTab::Terminal {
                id, layout, ..
            } if id == tab_id => Some(layout),
            _ => None,
        })?;
    let pane_ids = layout.pane_ids();
    let pane_id = snapshot
        .focused_pane_id
        .as_ref()
        .filter(|focused| pane_ids.contains(focused))
        .cloned()
        .or_else(|| pane_ids.first().cloned())?;
    let pane = root.workspace_runtime.pane(&pane_id)?;
    if pane.tab_id != *tab_id || pane.phase != RuntimePanePhase::Ready {
        return None;
    }
    let session_id = pane.session_id.clone()?;
    let Some(SessionTarget::Ssh(target)) = pane.target.as_ref() else {
        return None;
    };
    Some((
        target.host_id.clone(),
        session_id,
        SessionOwner::Ui {
            tab_id: tab_id.clone(),
            pane_id,
        },
    ))
}

/// A immutable current scope is created; the `forward` parameter can be left empty. However, asynchronous reading is still performed with isolation between the host and the pane.
fn current_scope(
    selected_host_id: Option<HostId>,
    selected_forward_id: Option<String>,
    target: Option<(HostId, SessionId, SessionOwner)>,
) -> Option<ProxyCurrentScope> {
    let (host_id, session_id, owner) = target?;
    Some(ProxyCurrentScope {
        selected_host_id,
        host_id,
        forward_id: selected_forward_id,
        session_id,
        owner,
    })
}

/// Projecting the trusted shell tracker as a gate operation; both screen text and the focus of the old UI do not contribute to the ability inference.
fn current_availability(context: &TerminalCommandContext) -> ProxyCurrentAvailability {
    match context.availability {
        TerminalCommandAvailability::Available
            if context.prompt_ready && context.prompt_line_empty && !context.alternate_screen =>
        {
            ProxyCurrentAvailability::Ready
        }
        TerminalCommandAvailability::Unavailable(
            TerminalCommandUnavailableReason::ShellIntegrationDisabled
            | TerminalCommandUnavailableReason::ShellIntegrationNotObserved,
        ) => ProxyCurrentAvailability::ShellIntegrationUnavailable,
        TerminalCommandAvailability::Unavailable(
            TerminalCommandUnavailableReason::SessionNotRunning,
        ) => ProxyCurrentAvailability::SessionNotReady,
        _ => ProxyCurrentAvailability::PromptNotReady,
    }
}

/// Only when the read-back operation is successful, indicating that the changes have been applied, restored, or never tracked, can the next user operation be unlocked.
fn current_application_from_readback(
    request: &CurrentTerminalProxyRequest,
    result: &TerminalProxyReconcileResult,
) -> ProxyCurrentApplication {
    if result.forward_id != request.forward_id
        || result.session_id != request.binding.session_id
        || result.session_generation != request.binding.session_generation
    {
        return ProxyCurrentApplication::OutcomeUnknown;
    }
    match &result.outcome {
        TerminalProxyReconcileOutcome::Applied
        | TerminalProxyReconcileOutcome::AppliedWithChanges => ProxyCurrentApplication::Applied,
        TerminalProxyReconcileOutcome::Restored
        | TerminalProxyReconcileOutcome::NotApplied
        | TerminalProxyReconcileOutcome::NoTrackedState => ProxyCurrentApplication::NotApplied,
        TerminalProxyReconcileOutcome::PartiallyRestored
        | TerminalProxyReconcileOutcome::SessionGenerationEnded
        | TerminalProxyReconcileOutcome::Busy
        | TerminalProxyReconcileOutcome::Unknown { .. }
        | TerminalProxyReconcileOutcome::ProbeFailed { .. }
        | TerminalProxyReconcileOutcome::NotAvailable { .. } => {
            ProxyCurrentApplication::OutcomeUnknown
        }
    }
}

/// The recovery/check request must match the original forwarding, complete owner/generation, and expected status as read-back.
///
/// @author kongweiguang
fn current_recovery_request_matches(
    recovery_forward_id: Option<&str>,
    current: &ProxyCurrentSession,
    requested_forward_id: &str,
    binding: &UiSessionBinding,
    expected_application: ProxyCurrentApplication,
) -> bool {
    recovery_forward_id == Some(requested_forward_id)
        && current.binding == *binding
        && current.application == expected_application
}

/// Only those who still hold the receipts for recoverable transactions will carry the original ID; final state deletion and the end of a generation do not falsify the ability to recover.
///
/// @author kongweiguang
fn recovery_forward_id_from_readback(
    request: &CurrentTerminalProxyRequest,
    result: &TerminalProxyReconcileResult,
) -> Option<String> {
    if request.forward_id != result.forward_id
        || request.binding.session_id != result.session_id
        || request.binding.session_generation != result.session_generation
        || matches!(
            &result.outcome,
            TerminalProxyReconcileOutcome::Restored
                | TerminalProxyReconcileOutcome::PartiallyRestored
                | TerminalProxyReconcileOutcome::NotApplied
                | TerminalProxyReconcileOutcome::NoTrackedState
                | TerminalProxyReconcileOutcome::SessionGenerationEnded
        )
    {
        None
    } else {
        Some(request.forward_id.clone())
    }
}

/// Read-back the unique proxy transactions based on session generation; does not rely on forwarding choices made by each panel when there are no tracking records.
///
/// @author kongweiguang
async fn read_current_proxy_session(
    proxy: TerminalProxyApplication,
    sessions: Arc<dyn kerminal_application::SessionService>,
    scope: ProxyCurrentScope,
    cancellation: CancellationToken,
) -> kerminal_application::AppResult<ProxyCurrentReadback> {
    let initial = sessions
        .terminal_command_context(scope.session_id.clone())
        .await?;
    if initial.session_id != scope.session_id || initial.owner != scope.owner {
        return Err(AppError::conflict("代理目标已切换到其它 UI 会话"));
    }
    let binding = UiSessionBinding {
        session_id: initial.session_id.clone(),
        owner: initial.owner.clone(),
        session_generation: initial.session_generation,
    };
    let reconciliation = if let Some(result) = proxy
        .reconcile_unique_current_application(binding.clone(), cancellation.clone())
        .await?
    {
        Some((
            CurrentTerminalProxyRequest {
                forward_id: result.forward_id.clone(),
                binding: binding.clone(),
            },
            result,
        ))
    } else {
        None
    };

    let verified = sessions
        .terminal_command_context(scope.session_id.clone())
        .await?;
    if verified.session_id != binding.session_id
        || verified.owner != binding.owner
        || verified.session_generation != binding.session_generation
    {
        return Err(AppError::conflict("代理状态读取期间 SSH 会话已重连"));
    }
    // There are no pending forward operations, and there is also no unique application record indicating that Kerminal has any unverified transactions. The “Unknown” status is not being manipulated at all.
    let application = reconciliation
        .as_ref()
        .map_or(ProxyCurrentApplication::NotApplied, |(request, result)| {
            current_application_from_readback(request, result)
        });
    let recovery_forward_id = reconciliation
        .as_ref()
        .and_then(|(request, result)| recovery_forward_id_from_readback(request, result));
    Ok(ProxyCurrentReadback {
        session: ProxyCurrentSession {
            host_id: scope.host_id,
            binding,
            availability: current_availability(&verified),
            application,
            shell_dialect: verified.shell_dialect,
        },
        recovery_forward_id,
    })
}

/// Map the reasons for not applying use cases to stable UI categories, avoiding any leakage of
/// low-level commands or transport text to the interface. Structured security reasons will be
/// displayed only during automatic application/retry processes, while shell commands or execution
/// outputs will not be included in the workspace notifications.
///
/// @author kongweiguang
fn initial_proxy_outcome_message(
    outcome: &TerminalProxyApplyOutcome,
) -> Option<gpui_kit::SharedString> {
    let message = match outcome {
        TerminalProxyApplyOutcome::Applied
        | TerminalProxyApplyOutcome::Restored
        | TerminalProxyApplyOutcome::PartiallyRestored => return None,
        TerminalProxyApplyOutcome::NotApplied { reason } => match reason {
            TerminalProxyUnavailableReason::PromptNotReady => crate::locale::text(
                "终端提示符尚未就绪；可以重试原 SSH 会话的代理策略。",
                "The terminal prompt is not ready. You can retry the proxy policy for the original SSH session.",
            ),
            TerminalProxyUnavailableReason::PromptNotEmpty => crate::locale::text(
                "终端输入行非空；清空或提交当前输入后再重试。",
                "The terminal input line is not empty. Clear or submit it before retrying.",
            ),
            TerminalProxyUnavailableReason::AlternateScreen => crate::locale::text(
                "终端正在使用备用屏幕；退出该界面后可重试原代理策略。",
                "The terminal is using an alternate screen. Exit it before retrying the original proxy policy.",
            ),
            TerminalProxyUnavailableReason::ForwardNotFound => crate::locale::text(
                "未找到代理转发；请检查主机的端口转发配置。",
                "The proxy forward was not found. Check the host port-forward configuration.",
            ),
            TerminalProxyUnavailableReason::ForwardInactive => crate::locale::text(
                "代理转发当前未运行；请先启动转发。",
                "The proxy forward is not active. Start it before applying the policy.",
            ),
            TerminalProxyUnavailableReason::WrongForwardKind => crate::locale::text(
                "所选转发不是 SOCKS 代理转发。",
                "The selected forward is not a SOCKS proxy.",
            ),
            TerminalProxyUnavailableReason::NoProxyEndpoint => crate::locale::text(
                "代理转发没有可用端点。",
                "The proxy forward has no usable endpoint.",
            ),
            TerminalProxyUnavailableReason::SessionNotFound
            | TerminalProxyUnavailableReason::SessionNotRunning => crate::locale::text(
                "原终端会话不再运行，未应用代理。",
                "The original terminal session is no longer running; the proxy was not applied.",
            ),
            TerminalProxyUnavailableReason::SessionBindingMismatch => crate::locale::text(
                "原终端绑定已变化，未应用代理。",
                "The original terminal binding changed; the proxy was not applied.",
            ),
            TerminalProxyUnavailableReason::TargetNotSsh => crate::locale::text(
                "该会话不是 SSH 终端，不支持此代理策略。",
                "This is not an SSH terminal; the proxy policy is unsupported.",
            ),
            TerminalProxyUnavailableReason::HostMismatch => crate::locale::text(
                "代理转发与原 SSH 主机不匹配。",
                "The proxy forward does not belong to the original SSH host.",
            ),
            TerminalProxyUnavailableReason::InitialCommandPresent => crate::locale::text(
                "此 SSH 会话带有初始命令，不会自动插入代理命令。",
                "This SSH session has an initial command, so no proxy command was injected.",
            ),
            TerminalProxyUnavailableReason::ShellIntegrationUnavailable => crate::locale::text(
                "当前 Shell 集成不可用，未应用代理。",
                "Shell integration is unavailable; the proxy was not applied.",
            ),
            TerminalProxyUnavailableReason::UnsupportedShellDialect => crate::locale::text(
                "当前 Shell 方言不支持代理脚本。",
                "The current shell dialect does not support the proxy script.",
            ),
            TerminalProxyUnavailableReason::PolicyChanged => crate::locale::text(
                "代理策略已变化，请刷新后重试。",
                "The proxy policy changed. Refresh and try again.",
            ),
            TerminalProxyUnavailableReason::AttemptAlreadyProcessed => crate::locale::text(
                "该代理尝试已处理，不能重复应用。",
                "This proxy attempt was already processed and cannot be replayed.",
            ),
            TerminalProxyUnavailableReason::AlreadyApplied => crate::locale::text(
                "代理已应用到此会话。",
                "The proxy is already applied to this session.",
            ),
            TerminalProxyUnavailableReason::RestoreStateUnavailable => crate::locale::text(
                "没有可验证的代理恢复状态。",
                "No verified proxy restore state is available.",
            ),
            TerminalProxyUnavailableReason::TrackingCapacityReached => crate::locale::text(
                "代理状态跟踪容量已满，未执行新的应用。",
                "Proxy state tracking is full; no new application was started.",
            ),
        },
        TerminalProxyApplyOutcome::Failed { .. } => crate::locale::text(
            "代理脚本执行失败，请核对当前终端。",
            "The proxy script failed. Check the current terminal.",
        ),
        TerminalProxyApplyOutcome::Unknown { .. } => crate::locale::text(
            "代理执行结果未知；先核对终端状态，不要再次发送脚本。",
            "The proxy result is unknown. Inspect the terminal before sending another script.",
        ),
    };
    Some(message)
}

fn unavailable_reason(reason: TerminalProxyUnavailableReason) -> ProxyUnavailableReason {
    match reason {
        TerminalProxyUnavailableReason::ForwardNotFound => ProxyUnavailableReason::ForwardNotFound,
        TerminalProxyUnavailableReason::ForwardInactive => ProxyUnavailableReason::ForwardInactive,
        TerminalProxyUnavailableReason::WrongForwardKind => {
            ProxyUnavailableReason::WrongForwardKind
        }
        TerminalProxyUnavailableReason::NoProxyEndpoint => ProxyUnavailableReason::NoProxyEndpoint,
        TerminalProxyUnavailableReason::SessionNotFound => ProxyUnavailableReason::SessionNotFound,
        TerminalProxyUnavailableReason::SessionNotRunning => {
            ProxyUnavailableReason::SessionNotRunning
        }
        TerminalProxyUnavailableReason::SessionBindingMismatch => {
            ProxyUnavailableReason::SessionBindingMismatch
        }
        TerminalProxyUnavailableReason::TargetNotSsh => ProxyUnavailableReason::TargetNotSsh,
        TerminalProxyUnavailableReason::HostMismatch => ProxyUnavailableReason::HostMismatch,
        TerminalProxyUnavailableReason::InitialCommandPresent => {
            ProxyUnavailableReason::InitialCommandPresent
        }
        TerminalProxyUnavailableReason::ShellIntegrationUnavailable => {
            ProxyUnavailableReason::ShellIntegrationUnavailable
        }
        TerminalProxyUnavailableReason::PromptNotReady => ProxyUnavailableReason::PromptNotReady,
        TerminalProxyUnavailableReason::PromptNotEmpty => ProxyUnavailableReason::PromptNotEmpty,
        TerminalProxyUnavailableReason::AlternateScreen => ProxyUnavailableReason::AlternateScreen,
        TerminalProxyUnavailableReason::UnsupportedShellDialect => {
            ProxyUnavailableReason::UnsupportedShellDialect
        }
        TerminalProxyUnavailableReason::PolicyChanged => ProxyUnavailableReason::PolicyChanged,
        TerminalProxyUnavailableReason::AttemptAlreadyProcessed => {
            ProxyUnavailableReason::AttemptAlreadyProcessed
        }
        TerminalProxyUnavailableReason::AlreadyApplied => ProxyUnavailableReason::AlreadyApplied,
        TerminalProxyUnavailableReason::RestoreStateUnavailable => {
            ProxyUnavailableReason::RestoreStateUnavailable
        }
        TerminalProxyUnavailableReason::TrackingCapacityReached => {
            ProxyUnavailableReason::TrackingCapacityReached
        }
    }
}

/// Discard sensitive application details. Only those information that has been confirmed to be accurate and belong to stable error categories will be displayed to users.
fn history_result(result: &TerminalProxyApplyResult) -> Option<ProxyHistoryResult> {
    match result.history_recorded {
        Some(true) => Some(ProxyHistoryResult::Recorded),
        Some(false) => Some(ProxyHistoryResult::Skipped(crate::locale::text(
            "命令历史未记录。",
            "Command history was not recorded.",
        ))),
        None if result.history_error_code.is_some() => Some(ProxyHistoryResult::Failed(
            crate::locale::text("命令历史写入失败。", "Command history could not be saved."),
        )),
        None => None,
    }
}

/// Merges the apply action and independent read-back into the final receipt; partial recovery always preserves the warning about manual user edits.
///
/// @author kongweiguang
fn current_operation_status(
    restoring: bool,
    operation: &kerminal_application::AppResult<TerminalProxyApplyResult>,
    application: ProxyCurrentApplication,
    cancelled: bool,
) -> ProxyOperationStatus {
    if operation
        .as_ref()
        .is_ok_and(|result| matches!(result.outcome, TerminalProxyApplyOutcome::PartiallyRestored))
    {
        return ProxyOperationStatus::Failed(crate::locale::text(
            "代理只恢复了部分变量；手动修改的值已保留。",
            "The proxy was only partially restored; manually changed values were kept.",
        ));
    }
    match application {
        ProxyCurrentApplication::OutcomeUnknown => ProxyOperationStatus::OutcomeUnknown,
        ProxyCurrentApplication::Applied if !restoring => ProxyOperationStatus::Applied,
        ProxyCurrentApplication::NotApplied if restoring => ProxyOperationStatus::Restored,
        ProxyCurrentApplication::Applied | ProxyCurrentApplication::NotApplied => {
            if cancelled
                && operation.as_ref().is_ok_and(|result| {
                    matches!(
                        &result.outcome,
                        TerminalProxyApplyOutcome::Unknown { .. }
                            | TerminalProxyApplyOutcome::PartiallyRestored
                    )
                })
            {
                return ProxyOperationStatus::Cancelled;
            }
            match operation {
                Ok(result) => match &result.outcome {
                    TerminalProxyApplyOutcome::NotApplied { reason } => {
                        ProxyOperationStatus::NotApplied(unavailable_reason(*reason))
                    }
                    TerminalProxyApplyOutcome::Failed { exit_code } => {
                        ProxyOperationStatus::Failed(crate::locale::text(
                            format!("终端返回退出码 {exit_code}。"),
                            format!("Terminal command exited with code {exit_code}."),
                        ))
                    }
                    TerminalProxyApplyOutcome::PartiallyRestored => {
                        ProxyOperationStatus::OutcomeUnknown
                    }
                    TerminalProxyApplyOutcome::Applied | TerminalProxyApplyOutcome::Restored => {
                        ProxyOperationStatus::Failed(crate::locale::text(
                            "终端回读与代理操作回执不一致。",
                            "The terminal readback did not match the operation receipt.",
                        ))
                    }
                    TerminalProxyApplyOutcome::Unknown { .. } => {
                        ProxyOperationStatus::Failed(crate::locale::text(
                            "状态回读已完成；本次操作没有形成预期代理状态。",
                            "Readback completed, but the operation did not reach the requested proxy state.",
                        ))
                    }
                },
                Err(_error) if cancelled => ProxyOperationStatus::Cancelled,
                Err(error) => {
                    ProxyOperationStatus::Failed(error.public_message().to_owned().into())
                }
            }
        }
    }
}

/// Write-back and read operations should be checked separately; a failed read cannot be disguised as a successful close, and a CAS failure cannot be dismissed due to a read-back with the same value.
///
/// @author kongweiguang
fn future_operation_error(
    result: &kerminal_application::AppResult<(
        kerminal_application::AppResult<FutureProxyApplyState>,
        kerminal_application::AppResult<FutureProxyApplyState>,
    )>,
    request: &FutureProxyApplyRequest,
) -> Option<gpui_kit::SharedString> {
    match result {
        Ok((write, Ok(state))) if state.host_id == request.host_id => {
            if let Err(error) = write {
                Some(error.public_message().to_owned().into())
            } else if state.forward_id != request.forward_id
                || request.expected_revision.checked_add(1) != Some(state.revision)
            {
                Some(crate::locale::text(
                    "代理设置已变化，请刷新后重试。",
                    "The proxy setting changed. Refresh and try again.",
                ))
            } else {
                None
            }
        }
        _ => Some(crate::locale::text(
            "代理设置结果未知，请刷新后核对。",
            "The proxy setting result is unknown. Refresh to verify it.",
        )),
    }
}

impl RootView {
    /// After the new UI SSH panel is successfully initialized, apply the saved proxy policies to the host based on the obtained session ID.
    ///
    /// Only the Ready owner who connects directly via SSH and has no initial commands will be able
    /// to enter this use case. During the asynchronous period, the binding will be rechecked again.
    /// Therefore, switching tabs, closing panes, or reconnecting will not apply the old policy to
    /// another session generation.
    ///
    /// @author kongweiguang
    pub(super) fn apply_proxy_policy_after_initial_ssh_ready(
        &mut self,
        binding: UiSessionBinding,
        cx: &mut Context<Self>,
    ) {
        let SessionOwner::Ui { tab_id, pane_id } = binding.owner.clone() else {
            return;
        };
        let session_id = binding.session_id.clone();
        let Some(pane) = self.workspace_runtime.pane(&pane_id) else {
            return;
        };
        if pane.phase != RuntimePanePhase::Ready
            || pane.tab_id != tab_id
            || pane.session_id.as_ref() != Some(&session_id)
            || !matches!(pane.target.as_ref(), Some(SessionTarget::Ssh(target)) if target.command.is_none())
        {
            return;
        }
        let Some(proxy) = self
            .services
            .operations
            .as_ref()
            .and_then(|operations| operations.terminal_proxy())
        else {
            return;
        };
        let key = ProxyTaskKey::InitialReady(session_id.clone());
        if self.proxy_runtime.is_active(&key) {
            return;
        }
        let cancellation = CancellationSlot::default();
        let ticket = self
            .proxy_runtime
            .begin(key, None, Some(cancellation.clone()));
        let executor = self.services.executor.clone();
        let sessions = self.services.sessions.clone();
        let cancellation_for_task = cancellation.clone();
        let expected_binding = binding.clone();
        let completion_binding = binding.clone();
        let task_session_id = session_id.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |token| {
                    cancellation_for_task.install(token.clone());
                    async move {
                        if token.is_cancelled() {
                            return Err(AppError::cancelled("自动代理应用已取消"));
                        }
                        let context = sessions
                            .terminal_command_context(task_session_id.clone())
                            .await?;
                        if context.session_id != expected_binding.session_id
                            || context.owner != expected_binding.owner
                            || context.session_generation != expected_binding.session_generation
                        {
                            return Ok(None);
                        }
                        proxy.on_ui_session_ready(expected_binding, token).await
                    }
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root.proxy_runtime.is_current(&ticket) {
                    return;
                }
                root.proxy_runtime.finish(&ticket);
                let still_same_ready_pane = root
                    .workspace_runtime
                    .pane(&pane_id)
                    .is_some_and(|pane| {
                        pane.phase == RuntimePanePhase::Ready
                            && pane.tab_id == tab_id
                            && pane.session_id.as_ref() == Some(&session_id)
                            && matches!(pane.target.as_ref(), Some(SessionTarget::Ssh(target)) if target.command.is_none())
                    });
                if !still_same_ready_pane {
                    return;
                }
                match result {
                    Ok(Some(attempt)) => {
                        root.record_initial_proxy_attempt(completion_binding.clone(), attempt, cx);
                    }
                    Ok(None) => {}
                    Err(error) if !cancellation.is_cancelled() => {
                        root.initial_proxy_notice = Some(InitialProxyNotice {
                            binding: completion_binding.clone(),
                            message: error.public_message().to_owned().into(),
                            retry_intent: None,
                            retrying: false,
                        });
                    }
                    Err(_) => {}
                }
                root.refresh_proxy_panel(cx);
                cx.notify();
            });
        });
        task.detach();
    }

    /// Displays structured security results, including information on whether actions are applied automatically or need to be retried. Unknown execution outcomes are not considered as replayable requests.
    fn record_initial_proxy_attempt(
        &mut self,
        binding: UiSessionBinding,
        attempt: FutureProxyAttemptResult,
        cx: &mut Context<Self>,
    ) {
        let FutureProxyAttemptResult {
            result,
            retry_intent,
        } = attempt;
        if result.session_id != binding.session_id
            || result.session_generation != binding.session_generation
        {
            self.initial_proxy_notice = Some(InitialProxyNotice {
                binding,
                message: crate::locale::text(
                    "代理结果与原终端代次不匹配；请先检查终端状态。",
                    "The proxy result does not match the captured terminal generation. Inspect the terminal first.",
                ),
                retry_intent: None,
                retrying: false,
            });
            cx.notify();
            return;
        }
        match initial_proxy_outcome_message(&result.outcome) {
            Some(message) => {
                self.initial_proxy_notice = Some(InitialProxyNotice {
                    binding,
                    message,
                    retry_intent,
                    retrying: false,
                });
            }
            None => self.initial_proxy_notice = None,
        }
        cx.notify();
    }

    /// Retries allow only the consumption of those single intentions issued by the application, using the original session binding and policy revision.
    pub(super) fn retry_initial_proxy_policy(&mut self, cx: &mut Context<Self>) {
        let Some(mut notice) = self.initial_proxy_notice.take() else {
            return;
        };
        if notice.retrying {
            self.initial_proxy_notice = Some(notice);
            return;
        }
        let Some(intent) = notice.retry_intent.take() else {
            self.initial_proxy_notice = Some(notice);
            return;
        };
        if !self.initial_proxy_binding_is_current(&notice.binding) {
            notice.message = crate::locale::text(
                "原 SSH 会话已关闭或代次变化，不能改用当前终端重试。",
                "The original SSH session is closed or changed; retry will not switch to the current terminal.",
            );
            notice.retrying = false;
            notice.retry_intent = None;
            self.initial_proxy_notice = Some(notice);
            cx.notify();
            return;
        }
        let Some(proxy) = self
            .services
            .operations
            .as_ref()
            .and_then(|operations| operations.terminal_proxy())
        else {
            notice.message = crate::locale::text(
                "代理服务不可用；本次重试授权已消费。",
                "The proxy service is unavailable; this retry authorization was consumed.",
            );
            notice.retrying = false;
            self.initial_proxy_notice = Some(notice);
            cx.notify();
            return;
        };
        let binding = notice.binding.clone();
        notice.message = crate::locale::text(
            "正在重试原 SSH 会话的代理策略…",
            "Retrying the proxy policy for the original SSH session…",
        );
        notice.retrying = true;
        self.initial_proxy_notice = Some(notice);
        let cancellation = CancellationSlot::default();
        let ticket = self.proxy_runtime.begin(
            ProxyTaskKey::InitialReady(binding.session_id.clone()),
            None,
            Some(cancellation.clone()),
        );
        let executor = self.services.executor.clone();
        let cancellation_for_task = cancellation.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |token| {
                    cancellation_for_task.install(token.clone());
                    async move {
                        if token.is_cancelled() {
                            return Err(AppError::cancelled("代理策略重试已取消"));
                        }
                        proxy.retry_not_applied(intent, token).await
                    }
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root.proxy_runtime.is_current(&ticket) {
                    return;
                }
                root.proxy_runtime.finish(&ticket);
                let same_notice = root
                    .initial_proxy_notice
                    .as_ref()
                    .is_some_and(|notice| notice.binding == binding && notice.retrying);
                if !same_notice {
                    return;
                }
                if !root.initial_proxy_binding_is_current(&binding) {
                    root.initial_proxy_notice = Some(InitialProxyNotice {
                        binding,
                        message: crate::locale::text(
                            "原 SSH 会话已关闭或代次变化；重试结果未转用其它终端。",
                            "The original SSH session changed; the result was not applied to another terminal.",
                        ),
                        retry_intent: None,
                        retrying: false,
                    });
                } else {
                    match result {
                        Ok(attempt) => {
                            root.record_initial_proxy_attempt(binding, attempt, cx);
                        }
                        Err(error) if !cancellation.is_cancelled() => {
                            root.initial_proxy_notice = Some(InitialProxyNotice {
                                binding,
                                message: error.public_message().to_owned().into(),
                                retry_intent: None,
                                retrying: false,
                            });
                        }
                        Err(_) => {
                            root.initial_proxy_notice = Some(InitialProxyNotice {
                                binding,
                                message: crate::locale::text("代理策略重试已取消。", "Proxy policy retry was cancelled."),
                                retry_intent: None,
                                retrying: false,
                            });
                        }
                    }
                }
                root.refresh_proxy_panel(cx);
                cx.notify();
            });
        });
        task.detach();
    }

    /// It can be confirmed that the results of the automatic proxy configuration still belong to the same “Ready SSH” panel. The newly selected tab will not replace the previously bound panel.
    pub(super) fn initial_proxy_binding_is_current(&self, binding: &UiSessionBinding) -> bool {
        let kerminal_domain::sessions::SessionOwner::Ui { tab_id, pane_id } = &binding.owner else {
            return false;
        };
        let pane_is_current = self.workspace_runtime.pane(pane_id).is_some_and(|pane| {
            pane.phase == RuntimePanePhase::Ready
                && pane.tab_id == *tab_id
                && pane.session_id.as_ref() == Some(&binding.session_id)
                && matches!(
                    pane.target.as_ref(),
                    Some(SessionTarget::Ssh(target)) if target.command.is_none()
                )
        });
        if !pane_is_current {
            return false;
        }
        let registered = self
            .pane_input_handlers
            .get(&binding.session_id)
            .map(|registration| &registration.binding);
        let cached = self
            .terminal_command_contexts
            .get(&binding.session_id)
            .map(|context| &context.binding);
        match (registered, cached) {
            (Some(registered), Some(cached)) => registered == binding && cached == binding,
            (Some(registered), None) => registered == binding,
            (None, Some(cached)) => cached == binding,
            // In the case of a general blur, the pane handler will be temporarily disabled. Without re-binding and retrying, the opaque application token will still function as the generation CAS.
            (None, None) => true,
        }
    }

    /// The panel retains the ability to make independent selections. When pointing to the same terminal, a single authoritative read-back is shared.
    ///
    /// @author kongweiguang
    pub(super) fn refresh_proxy_panel(&mut self, cx: &mut Context<Self>) {
        let panels = self.proxy_panels();
        if panels.is_empty() {
            return;
        }
        let proxy = self
            .services
            .operations
            .as_ref()
            .and_then(|operations| operations.terminal_proxy());
        for panel in panels {
            self.refresh_proxy_panel_entity(panel, proxy.clone(), cx);
        }
        self.proxy_runtime.cancel_unobserved_current_read();
    }

    /// The main operation page remains available continuously. Before the tag is changed, the old Ports entities can be skipped, to prevent the new pane from clearing their original selections.
    ///
    /// @author kongweiguang
    fn proxy_panels(&self) -> Vec<Entity<ProxyApplicationPanel>> {
        let tools_current = self.tab_tool_contents_are_current();
        self.proxy_panel
            .iter()
            .cloned()
            .chain(
                self.tool_rail_proxy_panels
                    .values()
                    .filter(|_| tools_current)
                    .cloned(),
            )
            .collect()
    }

    /// After the script review is completed, only those refreshes that were delayed due to the mutually exclusive gate will be performed. Regular reviews do not require additional probes.
    ///
    /// @author kongweiguang
    fn resume_deferred_proxy_refresh(&mut self, cx: &mut Context<Self>) {
        if self
            .proxy_panels()
            .iter()
            .any(|panel| panel.read(cx).is_current_refreshing())
        {
            self.refresh_proxy_panel(cx);
        }
    }

    /// Each panel checks its own selection and future strategies, while the terminal reads-back incorporates the shared batches from the same session.
    ///
    /// @author kongweiguang
    fn refresh_proxy_panel_entity(
        &mut self,
        panel: Entity<ProxyApplicationPanel>,
        proxy: Option<TerminalProxyApplication>,
        cx: &mut Context<Self>,
    ) {
        let panel_id = panel.entity_id();
        let Some(proxy) = proxy else {
            panel.update(cx, |panel, cx| {
                panel.set_current_session(None, None, cx);
                panel.set_future_projection(
                    ProxyFutureProjection::Unavailable { host_id: None },
                    cx,
                );
            });
            self.proxy_runtime.cancel_stale_current(panel_id, None);
            self.proxy_runtime.cancel_future_read(panel_id);
            return;
        };

        let selected_host_id = panel.read(cx).host_id().cloned();
        let selected_forward_id = panel.read(cx).selected_forward_id().map(str::to_owned);
        let scope = current_scope(
            selected_host_id.clone(),
            selected_forward_id,
            active_ui_ssh_target(self),
        )
        .filter(|scope| self.proxy_scope_is_readable(scope));
        self.proxy_runtime
            .cancel_stale_current(panel_id, scope.as_ref());
        match scope {
            Some(scope) => {
                let binding = self.proxy_refresh_binding(&scope);
                panel.update(cx, |panel, cx| {
                    panel.begin_current_refresh(&scope.host_id, binding.as_ref(), cx)
                });
                if !self.proxy_runtime.has_current_operation(&scope) {
                    self.refresh_current_proxy_state(panel.clone(), proxy.clone(), scope, cx);
                }
            }
            None => {
                panel.update(cx, |panel, cx| panel.set_current_session(None, None, cx));
            }
        }

        match selected_host_id {
            Some(host_id) => {
                panel.update(cx, |panel, cx| panel.begin_future_refresh(&host_id, cx));
                self.refresh_future_proxy_state(panel, proxy, host_id, cx);
            }
            None => {
                self.proxy_runtime.cancel_future_read(panel_id);
                panel.update(cx, |panel, cx| {
                    panel.set_future_projection(
                        ProxyFutureProjection::Unavailable { host_id: None },
                        cx,
                    );
                });
            }
        }
    }

    /// If the disconnection has been confirmed or reconnection is in progress, the old projection will be revoked and the probe will be paused. This can still be done for the first time without service observation.
    ///
    /// @author kongweiguang
    fn proxy_scope_is_readable(&self, scope: &ProxyCurrentScope) -> bool {
        let SessionOwner::Ui { tab_id, pane_id } = &scope.owner else {
            return false;
        };
        if self
            .session_action_projection(pane_id)
            .is_some_and(|state| state.busy)
        {
            return false;
        }
        let Some(pane) = self.workspace_runtime.pane(pane_id) else {
            return false;
        };
        let Some(target) = pane.target.as_ref() else {
            return false;
        };
        self.session_reconnect
            .panel_observation(pane_id, tab_id, &scope.session_id, target)
            .is_none_or(|observation| observation.lifecycle == SessionLifecycle::Running)
    }

    /// The reuse reconnect coordinator monitors services related to the lifecycle and generation. It is prohibited to retain old proxy transactions during reconnection.
    ///
    /// @author kongweiguang
    fn proxy_refresh_binding(&self, scope: &ProxyCurrentScope) -> Option<UiSessionBinding> {
        let SessionOwner::Ui { tab_id, pane_id } = &scope.owner else {
            return None;
        };
        let pane = self.workspace_runtime.pane(pane_id)?;
        let target = pane.target.as_ref()?;
        let observation =
            self.session_reconnect
                .panel_observation(pane_id, tab_id, &scope.session_id, target);
        trusted_proxy_refresh_binding(
            scope,
            observation.map(|observation| (observation.binding, observation.lifecycle)),
        )
    }

    /// Before projecting the reply form, check the reconnect status and the number of generations that have been observed again. This helps prevent the old read reply from being filled into new sessions with the same ID.
    ///
    /// @author kongweiguang
    fn proxy_readback_binding_is_current(
        &self,
        scope: &ProxyCurrentScope,
        binding: &UiSessionBinding,
    ) -> bool {
        let SessionOwner::Ui { tab_id, pane_id } = &scope.owner else {
            return false;
        };
        let Some(pane) = self.workspace_runtime.pane(pane_id) else {
            return false;
        };
        let Some(target) = pane.target.as_ref() else {
            return false;
        };
        let observation =
            self.session_reconnect
                .panel_observation(pane_id, tab_id, &scope.session_id, target);
        let reconnecting = self
            .session_action_projection(pane_id)
            .is_some_and(|state| state.busy);
        if !proxy_readback_matches_observation(
            binding,
            observation.map(|value| (value.binding, value.lifecycle)),
            reconnecting,
        ) {
            return false;
        }
        self.pane_input_handlers
            .get(&binding.session_id)
            .is_none_or(|entry| entry.binding == *binding)
            && self
                .terminal_command_contexts
                .get(&binding.session_id)
                .is_none_or(|entry| entry.binding == *binding)
    }

    /// Distribute intentions based on clear panel sources; also check the host and session for local failures, to avoid conflicts with the new target after switching.
    ///
    /// @author kongweiguang
    pub(super) fn handle_proxy_panel_event(
        &mut self,
        source: Entity<ProxyApplicationPanel>,
        event: &ProxyPanelEvent,
        cx: &mut Context<Self>,
    ) {
        if !self.proxy_panel_is_current(&source) {
            return;
        }
        match event {
            ProxyPanelEvent::OperationError {
                host_id,
                binding,
                message,
            } => {
                let panel = source.read(cx);
                let binding_matches = binding.as_ref().is_none_or(|binding| {
                    panel
                        .current_session()
                        .is_some_and(|session| &session.binding == binding)
                        && active_ui_ssh_target(self).is_some_and(|(_, session_id, owner)| {
                            session_id == binding.session_id && owner == binding.owner
                        })
                });
                if panel.host_id() == host_id.as_ref() && binding_matches {
                    self.status = Some(message.clone());
                    cx.notify();
                }
            }
            ProxyPanelEvent::SelectionChanged {
                host_id,
                forward_id,
            } => {
                let selected = source.read(cx);
                if selected.host_id() == host_id.as_ref()
                    && selected.selected_forward_id() == forward_id.as_deref()
                {
                    self.refresh_proxy_panel(cx);
                }
            }
            ProxyPanelEvent::ApplyCurrentRequested {
                request_id,
                forward_id,
                binding,
            } => self.start_current_proxy_operation(
                source,
                *request_id,
                forward_id.clone(),
                binding.clone(),
                false,
                cx,
            ),
            ProxyPanelEvent::RestoreCurrentRequested {
                request_id,
                forward_id,
                binding,
            } => self.start_current_proxy_operation(
                source,
                *request_id,
                forward_id.clone(),
                binding.clone(),
                true,
                cx,
            ),
            ProxyPanelEvent::ReconcileCurrentRequested {
                request_id,
                forward_id,
                binding,
            } => self.start_current_proxy_reconciliation(
                source,
                *request_id,
                forward_id.clone(),
                binding.clone(),
                cx,
            ),
            ProxyPanelEvent::SetFutureRequested {
                request_id,
                host_id,
                expected_revision,
                forward_id,
            } => self.start_future_proxy_operation(
                source,
                *request_id,
                host_id.clone(),
                *expected_revision,
                forward_id.clone(),
                cx,
            ),
            ProxyPanelEvent::ReviewProfileScriptRequested {
                request_id,
                forward_id,
                shell_dialect,
            } => self.start_proxy_script_review(
                source,
                *request_id,
                forward_id.clone(),
                *shell_dialect,
                cx,
            ),
            ProxyPanelEvent::CancelRequested { request_id } => {
                self.proxy_runtime
                    .cancel_panel_request(source.entity_id(), *request_id);
            }
        }
    }

    /// Currently, the binding query only returns results related to the actual “ready” status. Actions such as SFTP, Agent management, background processes, and those not related to SSH are all returned as “false”.
    fn proxy_current_scope_matches(
        &self,
        source: &Entity<ProxyApplicationPanel>,
        scope: &ProxyCurrentScope,
        cx: &Context<Self>,
    ) -> bool {
        if !self.proxy_panel_is_current(source) {
            return false;
        }
        let Some((host_id, session_id, owner)) = active_ui_ssh_target(self) else {
            return false;
        };
        let selected = source.read(cx);
        host_id == scope.host_id
            && session_id == scope.session_id
            && owner == scope.owner
            && selected.host_id() == scope.selected_host_id.as_ref()
            && selected.selected_forward_id() == scope.forward_id.as_deref()
    }

    /// The EntityId is determined by the independent panels registered by the Root. Late subscriptions will not affect the already replaced panels.
    fn proxy_panel_is_current(&self, source: &Entity<ProxyApplicationPanel>) -> bool {
        self.proxy_panel
            .as_ref()
            .is_some_and(|panel| panel.entity_id() == source.entity_id())
            || self
                .tool_rail_proxy_panels
                .values()
                .any(|panel| panel.entity_id() == source.entity_id())
    }

    /// Reading the future policies for the selected host. Only the actual failures of the current host are reported; any submitted CAS changes are not allowed.
    ///
    /// @author kongweiguang
    fn refresh_future_proxy_state(
        &mut self,
        panel: Entity<ProxyApplicationPanel>,
        proxy: TerminalProxyApplication,
        host_id: HostId,
        cx: &mut Context<Self>,
    ) {
        let panel_id = panel.entity_id();
        let cancellation = CancellationSlot::default();
        let ticket = self.proxy_runtime.begin(
            ProxyTaskKey::FutureRead(panel_id),
            None,
            Some(cancellation.clone()),
        );
        let executor = self.services.executor.clone();
        let cancellation_for_task = cancellation.clone();
        let task = cx.spawn(async move |this, cx| {
            let query_host = host_id.clone();
            let result = executor
                .run(move |token| {
                    cancellation_for_task.install(token.clone());
                    async move {
                        if token.is_cancelled() {
                            return Err(AppError::cancelled("代理策略读取已取消"));
                        }
                        let state = proxy.future_state(query_host.clone()).await?;
                        if token.is_cancelled() {
                            return Err(AppError::cancelled("代理策略读取已取消"));
                        }
                        Ok(state)
                    }
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root.proxy_runtime.is_current(&ticket) {
                    return;
                }
                root.proxy_runtime.finish(&ticket);
                if !root.proxy_panel_is_current(&panel)
                    || panel.read(cx).host_id() != Some(&host_id)
                {
                    return;
                }
                if let Err(error) = &result
                    && !cancellation.is_cancelled()
                {
                    root.status = Some(error.public_message().to_owned().into());
                    cx.notify();
                } else if result.as_ref().is_ok_and(|state| state.host_id != host_id) {
                    root.status = Some(crate::locale::text(
                        "代理设置读取与当前主机不匹配，请刷新后重试。",
                        "The proxy settings belong to a different host. Refresh and try again.",
                    ));
                    cx.notify();
                }
                panel.update(cx, |panel, cx| match result {
                    Ok(state) if state.host_id == host_id => panel.set_future_projection(
                        ProxyFutureProjection::Ready {
                            host_id: state.host_id,
                            forward_id: state.forward_id,
                            revision: state.revision,
                        },
                        cx,
                    ),
                    Ok(_) | Err(_) => panel.finish_failed_future_refresh(&host_id, cx),
                });
            });
        });
        task.detach();
    }

    /// A terminal can only run the authoritative shell read-back once. After completion, each panel snapshot needs to be reviewed individually before the results are shared.
    ///
    /// @author kongweiguang
    fn refresh_current_proxy_state(
        &mut self,
        panel: Entity<ProxyApplicationPanel>,
        proxy: TerminalProxyApplication,
        scope: ProxyCurrentScope,
        cx: &mut Context<Self>,
    ) {
        let Some((ticket, cancellation)) = self
            .proxy_runtime
            .begin_or_join_current_read(panel.entity_id(), scope.clone())
        else {
            return;
        };
        let executor = self.services.executor.clone();
        let sessions = self.services.sessions.clone();
        let cancellation_for_task = cancellation.clone();
        let task = cx.spawn(async move |this, cx| {
            let query_proxy = proxy.clone();
            let query_scope = scope.clone();
            let query_sessions = sessions.clone();
            let result = executor
                .run(move |token| {
                    cancellation_for_task.install(token.clone());
                    async move {
                        if token.is_cancelled() {
                            return Err(AppError::cancelled("代理状态读取已取消"));
                        }
                        read_current_proxy_session(query_proxy, query_sessions, query_scope, token)
                            .await
                    }
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                let Some(read) = root.proxy_runtime.finish_current_read(&ticket) else {
                    return;
                };
                if read.cancellation.is_cancelled() {
                    if !read.waiters.is_empty() {
                        root.refresh_proxy_panel(cx);
                    }
                    return;
                }
                for panel in root.proxy_panels() {
                    let Some(scope) = read.waiters.get(&panel.entity_id()) else {
                        continue;
                    };
                    if !root.proxy_current_scope_matches(&panel, scope, cx) {
                        continue;
                    }
                    if let Ok(readback) = &result
                        && !root.proxy_readback_binding_is_current(scope, &readback.session.binding)
                    {
                        panel.update(cx, |panel, cx| panel.set_current_session(None, None, cx));
                        continue;
                    }
                    let binding = if result.is_err() {
                        root.proxy_refresh_binding(scope).filter(|binding| {
                            root.proxy_readback_binding_is_current(scope, binding)
                        })
                    } else {
                        None
                    };
                    panel.update(cx, |panel, cx| match &result {
                        Ok(readback) => panel.set_current_session(
                            Some(readback.session.clone()),
                            readback.recovery_forward_id.clone(),
                            cx,
                        ),
                        Err(_) => panel.finish_failed_current_refresh(
                            &scope.host_id,
                            binding.as_ref(),
                            cx,
                        ),
                    });
                    if let Err(error) = &result {
                        root.status = Some(error.public_message().to_owned().into());
                    }
                }
            });
        });
        task.detach();
    }

    /// The unknown check only examines the original transaction and rechecks the session generation, without triggering any apply or restore side effects.
    ///
    /// @author kongweiguang
    fn start_current_proxy_reconciliation(
        &mut self,
        source: Entity<ProxyApplicationPanel>,
        request_id: u64,
        forward_id: String,
        binding: UiSessionBinding,
        cx: &mut Context<Self>,
    ) {
        let Some(proxy) = self
            .services
            .operations
            .as_ref()
            .and_then(|operations| operations.terminal_proxy())
        else {
            self.status = Some(crate::locale::text(
                "代理服务不可用。",
                "Proxy service is unavailable.",
            ));
            cx.notify();
            source.update(cx, |panel, cx| {
                panel.finish_current_operation(
                    request_id,
                    ProxyOperationStatus::Failed(crate::locale::text(
                        "代理服务不可用。",
                        "Proxy service is unavailable.",
                    )),
                    None,
                    cx,
                );
            });
            return;
        };
        let selected = source.read(cx);
        let Some(current) = selected.current_session().cloned() else {
            self.status = Some(crate::locale::text(
                "当前 SSH 会话已失效，请刷新后重试。",
                "The current SSH session is no longer available. Refresh and retry.",
            ));
            cx.notify();
            source.update(cx, |panel, cx| {
                panel.finish_current_operation(
                    request_id,
                    ProxyOperationStatus::Failed(crate::locale::text(
                        "当前 SSH 会话已失效，请刷新后重试。",
                        "The current SSH session is no longer available. Refresh and retry.",
                    )),
                    None,
                    cx,
                );
            });
            return;
        };
        let selected_forward_id = selected.selected_forward_id().map(str::to_owned);
        let scope = ProxyCurrentScope {
            selected_host_id: selected.host_id().cloned(),
            host_id: current.host_id.clone(),
            forward_id: selected_forward_id,
            session_id: binding.session_id.clone(),
            owner: binding.owner.clone(),
        };
        if !current_recovery_request_matches(
            selected.current_recovery_forward_id(),
            &current,
            &forward_id,
            &binding,
            ProxyCurrentApplication::OutcomeUnknown,
        ) || current.availability != ProxyCurrentAvailability::Ready
            || !self.proxy_current_scope_matches(&source, &scope, cx)
        {
            source.update(cx, |panel, cx| {
                panel.finish_current_operation(
                    request_id,
                    ProxyOperationStatus::Cancelled,
                    None,
                    cx,
                );
            });
            return;
        }

        if self.proxy_runtime.has_current_operation(&scope)
            || self.proxy_runtime.has_current_read(&scope)
        {
            let message = crate::locale::text(
                "当前终端正在处理代理，请稍后重试。",
                "The terminal is processing a proxy operation. Try again shortly.",
            );
            self.status = Some(message.clone());
            source.update(cx, |panel, cx| {
                panel.finish_current_operation(
                    request_id,
                    ProxyOperationStatus::Failed(message),
                    None,
                    cx,
                )
            });
            cx.notify();
            return;
        }

        let panel_id = source.entity_id();
        self.proxy_runtime
            .cancel_stale_current(panel_id, Some(&scope));
        let cancellation = CancellationSlot::default();
        let ticket = self.proxy_runtime.begin(
            ProxyTaskKey::PanelRequest(panel_id, request_id),
            Some(scope.clone()),
            Some(cancellation.clone()),
        );
        let executor = self.services.executor.clone();
        let sessions = self.services.sessions.clone();
        let request = CurrentTerminalProxyRequest {
            forward_id,
            binding,
        };
        let cancellation_for_task = cancellation.clone();
        let task = cx.spawn(async move |this, cx| {
            let query_proxy = proxy;
            let query_request = request.clone();
            let query_current = current.clone();
            let query_sessions = sessions.clone();
            let reconciliation = executor
                .run(move |token| {
                    cancellation_for_task.install(token.clone());
                    async move {
                        if token.is_cancelled() {
                            return Err(AppError::cancelled("代理状态核对已取消"));
                        }
                        let result = query_proxy
                            .reconcile_current(query_request.clone(), token)
                            .await?;
                        let verified = query_sessions
                            .terminal_command_context(query_request.binding.session_id.clone())
                            .await?;
                        if verified.session_id != query_request.binding.session_id
                            || verified.owner != query_request.binding.owner
                            || verified.session_generation
                                != query_request.binding.session_generation
                        {
                            return Err(AppError::conflict("代理状态核对期间 SSH 会话已重连"));
                        }
                        let application =
                            current_application_from_readback(&query_request, &result);
                        let recovery_forward_id =
                            recovery_forward_id_from_readback(&query_request, &result);
                        Ok(ProxyCurrentReadback {
                            session: ProxyCurrentSession {
                                host_id: query_current.host_id,
                                binding: query_current.binding,
                                availability: current_availability(&verified),
                                application,
                                shell_dialect: verified.shell_dialect,
                            },
                            recovery_forward_id,
                        })
                    }
                })
                .await;

            let _ = this.update(cx, |root, cx| {
                if !root.proxy_runtime.is_current(&ticket) {
                    return;
                }
                root.proxy_runtime.finish(&ticket);
                if !root.proxy_panel_is_current(&source) {
                    root.resume_deferred_proxy_refresh(cx);
                    return;
                }
                if !root.proxy_current_scope_matches(&source, &scope, cx) {
                    source.update(cx, |panel, cx| {
                        panel.finish_current_operation(
                            request_id,
                            if cancellation.is_cancelled() {
                                ProxyOperationStatus::Cancelled
                            } else {
                                ProxyOperationStatus::OutcomeUnknown
                            },
                            None,
                            cx,
                        );
                    });
                    root.resume_deferred_proxy_refresh(cx);
                    return;
                }
                source.update(cx, |panel, cx| {
                    let status = match &reconciliation {
                        Ok(readback) => match readback.session.application {
                            ProxyCurrentApplication::Applied => ProxyOperationStatus::Reconciled,
                            ProxyCurrentApplication::NotApplied => {
                                ProxyOperationStatus::NotApplied(
                                    ProxyUnavailableReason::RestoreStateUnavailable,
                                )
                            }
                            ProxyCurrentApplication::OutcomeUnknown => {
                                ProxyOperationStatus::OutcomeUnknown
                            }
                        },
                        Err(_) if cancellation.is_cancelled() => ProxyOperationStatus::Cancelled,
                        Err(error) => {
                            ProxyOperationStatus::Failed(error.public_message().to_owned().into())
                        }
                    };
                    if let Some(message) = proxy_status_error(&status) {
                        root.status = Some(message);
                        cx.notify();
                    }
                    if let Ok(readback) = &reconciliation {
                        panel.set_current_session(
                            Some(readback.session.clone()),
                            readback.recovery_forward_id.clone(),
                            cx,
                        );
                    }
                    panel.finish_current_operation(request_id, status, None, cx);
                });
                root.refresh_proxy_panel(cx);
            });
        });
        task.detach();
    }

    /// Apply/restore the shared freeze binding. This ensures that the ID is no longer tied to the currently selected items, thereby preventing loss of ownership in case of forwarding interruption.
    ///
    /// @author kongweiguang
    fn start_current_proxy_operation(
        &mut self,
        source: Entity<ProxyApplicationPanel>,
        request_id: u64,
        forward_id: String,
        binding: UiSessionBinding,
        restoring: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(proxy) = self
            .services
            .operations
            .as_ref()
            .and_then(|operations| operations.terminal_proxy())
        else {
            self.status = Some(crate::locale::text(
                "代理服务不可用。",
                "Proxy service is unavailable.",
            ));
            cx.notify();
            source.update(cx, |panel, cx| {
                panel.finish_current_operation(
                    request_id,
                    ProxyOperationStatus::Failed(crate::locale::text(
                        "代理服务不可用。",
                        "Proxy service is unavailable.",
                    )),
                    None,
                    cx,
                );
            });
            return;
        };
        let selected = source.read(cx);
        let Some(current) = selected.current_session().cloned() else {
            self.status = Some(crate::locale::text(
                "当前 SSH 会话已失效，请刷新后重试。",
                "The current SSH session is no longer available. Refresh and retry.",
            ));
            cx.notify();
            source.update(cx, |panel, cx| {
                panel.finish_current_operation(
                    request_id,
                    ProxyOperationStatus::Failed(crate::locale::text(
                        "当前 SSH 会话已失效，请刷新后重试。",
                        "The current SSH session is no longer available. Refresh and retry.",
                    )),
                    None,
                    cx,
                );
            });
            return;
        };
        let selected_forward_id = selected.selected_forward_id().map(str::to_owned);
        let target_matches = if restoring {
            current_recovery_request_matches(
                selected.current_recovery_forward_id(),
                &current,
                &forward_id,
                &binding,
                ProxyCurrentApplication::Applied,
            )
        } else {
            selected_forward_id.as_deref() == Some(forward_id.as_str())
                && current.binding == binding
                && current.application == ProxyCurrentApplication::NotApplied
        };
        if !target_matches
            || !self.proxy_current_scope_matches(
                &source,
                &ProxyCurrentScope {
                    selected_host_id: selected.host_id().cloned(),
                    host_id: current.host_id.clone(),
                    forward_id: selected_forward_id.clone(),
                    session_id: binding.session_id.clone(),
                    owner: binding.owner.clone(),
                },
                cx,
            )
        {
            source.update(cx, |panel, cx| {
                panel.finish_current_operation(
                    request_id,
                    ProxyOperationStatus::Cancelled,
                    None,
                    cx,
                );
            });
            return;
        }
        let current_recovery = current.clone();
        let recovery_forward_id = selected.current_recovery_forward_id().map(str::to_owned);
        let scope = ProxyCurrentScope {
            selected_host_id: selected.host_id().cloned(),
            host_id: current.host_id.clone(),
            forward_id: selected_forward_id,
            session_id: binding.session_id.clone(),
            owner: binding.owner.clone(),
        };
        if self.proxy_runtime.has_current_operation(&scope)
            || self.proxy_runtime.has_current_read(&scope)
        {
            let message = crate::locale::text(
                "当前终端正在处理代理，请稍后重试。",
                "The terminal is processing a proxy operation. Try again shortly.",
            );
            self.status = Some(message.clone());
            source.update(cx, |panel, cx| {
                panel.finish_current_operation(
                    request_id,
                    ProxyOperationStatus::Failed(message),
                    None,
                    cx,
                )
            });
            cx.notify();
            return;
        }
        let panel_id = source.entity_id();
        self.proxy_runtime
            .cancel_stale_current(panel_id, Some(&scope));
        let cancellation = CancellationSlot::default();
        let ticket = self.proxy_runtime.begin(
            ProxyTaskKey::PanelRequest(panel_id, request_id),
            Some(scope.clone()),
            Some(cancellation.clone()),
        );
        let executor = self.services.executor.clone();
        let sessions = self.services.sessions.clone();
        let request = CurrentTerminalProxyRequest {
            forward_id,
            binding,
        };
        let cancellation_for_task = cancellation.clone();
        let task = cx.spawn(async move |this, cx| {
            let operation_proxy = proxy.clone();
            let operation_request = request.clone();
            let operation_result = executor
                .run(move |token| {
                    cancellation_for_task.install(token.clone());
                    async move {
                        if token.is_cancelled() {
                            return Err(AppError::cancelled("代理操作已取消"));
                        }
                        if restoring {
                            operation_proxy
                                .restore_current(operation_request, token)
                                .await
                        } else {
                            operation_proxy
                                .apply_current(operation_request, token)
                                .await
                        }
                    }
                })
                .await;

            let readback_proxy = proxy;
            let readback_request = request.clone();
            let readback_scope = scope.clone();
            let readback = executor
                .run(move |token| async move {
                    read_current_proxy_session(readback_proxy, sessions, readback_scope, token)
                        .await
                        .and_then(|current| {
                            if current.session.binding.session_id
                                == readback_request.binding.session_id
                                && current.session.binding.owner == readback_request.binding.owner
                                && current.session.binding.session_generation
                                    == readback_request.binding.session_generation
                            {
                                Ok(current)
                            } else {
                                Err(AppError::conflict("代理操作回读与原会话代次不匹配"))
                            }
                        })
                })
                .await;

            let _ = this.update(cx, |root, cx| {
                if !root.proxy_runtime.is_current(&ticket) {
                    return;
                }
                root.proxy_runtime.finish(&ticket);
                if root.proxy_panel_is_current(&source) {
                    if root.proxy_current_scope_matches(&source, &scope, cx) {
                        source.update(cx, |panel, cx| {
                            if let Ok(readback) = &readback {
                                panel.set_current_session(
                                    Some(readback.session.clone()),
                                    readback.recovery_forward_id.clone(),
                                    cx,
                                );
                            } else if restoring {
                                let mut current = current_recovery.clone();
                                current.application = ProxyCurrentApplication::OutcomeUnknown;
                                panel.set_current_session(
                                    Some(current),
                                    recovery_forward_id.clone(),
                                    cx,
                                );
                            } else {
                                panel.set_current_session(None, None, cx);
                            }
                            let application = readback
                                .as_ref()
                                .map_or(ProxyCurrentApplication::OutcomeUnknown, |current| {
                                    current.session.application
                                });
                            let history = operation_result.as_ref().ok().and_then(history_result);
                            let cancelled = cancellation.is_cancelled();
                            let status = current_operation_status(
                                restoring,
                                &operation_result,
                                application,
                                cancelled,
                            );
                            if let Some(message) = proxy_status_error(&status) {
                                root.status = Some(message);
                                cx.notify();
                            }
                            panel.finish_current_operation(request_id, status, history, cx);
                        });
                    } else {
                        let status = if cancellation.is_cancelled() {
                            ProxyOperationStatus::Cancelled
                        } else {
                            ProxyOperationStatus::OutcomeUnknown
                        };
                        source.update(cx, |panel, cx| {
                            panel.finish_current_operation(request_id, status, None, cx);
                        });
                    }
                }
                // Multiple panels share the same subsequent read-back operation, preventing conflicts over the same transaction.
                root.refresh_proxy_panel(cx);
            });
        });
        task.detach();
    }

    /// The writing of future policies and the read-back of authoritative data are determined separately; any errors are only reported to the panel that is still on the original host.
    ///
    /// @author kongweiguang
    fn start_future_proxy_operation(
        &mut self,
        source: Entity<ProxyApplicationPanel>,
        request_id: u64,
        host_id: HostId,
        expected_revision: u64,
        forward_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if !self.proxy_panel_is_current(&source) || source.read(cx).host_id() != Some(&host_id) {
            source.update(cx, |panel, cx| {
                panel.set_operation_status(request_id, ProxyOperationStatus::Cancelled, cx);
            });
            return;
        }
        let Some(proxy) = self
            .services
            .operations
            .as_ref()
            .and_then(|operations| operations.terminal_proxy())
        else {
            self.status = Some(crate::locale::text(
                "代理服务不可用。",
                "Proxy service is unavailable.",
            ));
            cx.notify();
            source.update(cx, |panel, cx| {
                panel.set_future_projection(
                    ProxyFutureProjection::OutcomeUnknown {
                        host_id: host_id.clone(),
                    },
                    cx,
                );
                panel.set_operation_status(request_id, ProxyOperationStatus::OutcomeUnknown, cx);
            });
            return;
        };
        let panel_id = source.entity_id();
        self.proxy_runtime.cancel_future_read(panel_id);
        let ticket =
            self.proxy_runtime
                .begin(ProxyTaskKey::PanelRequest(panel_id, request_id), None, None);
        let executor = self.services.executor.clone();
        let request = FutureProxyApplyRequest {
            host_id: host_id.clone(),
            expected_revision,
            forward_id,
        };
        let task = cx.spawn(async move |this, cx| {
            let write_proxy = proxy.clone();
            let write_request = request.clone();
            let read_host = host_id.clone();
            let result = executor
                .run(move |_| async move {
                    let write = write_proxy.set_future(write_request).await;
                    let readback = write_proxy.future_state(read_host).await;
                    Ok((write, readback))
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root.proxy_runtime.is_current(&ticket) {
                    return;
                }
                root.proxy_runtime.finish(&ticket);
                if !root.proxy_panel_is_current(&source)
                    || source.read(cx).host_id() != Some(&host_id)
                {
                    return;
                }
                root.proxy_runtime.cancel_future_read(source.entity_id());
                if let Some(message) = future_operation_error(&result, &request) {
                    root.status = Some(message);
                    cx.notify();
                }
                source.update(cx, |panel, cx| match result {
                    Ok((write, Ok(state))) if state.host_id == host_id => {
                        let projection = ProxyFutureProjection::Ready {
                            host_id: state.host_id,
                            forward_id: state.forward_id,
                            revision: state.revision,
                        };
                        if let Err(error) = write {
                            panel.set_future_projection(projection, cx);
                            panel.set_operation_status(
                                request_id,
                                ProxyOperationStatus::Failed(
                                    error.public_message().to_owned().into(),
                                ),
                                cx,
                            );
                        } else if !panel.set_future_result(request_id, projection.clone(), cx) {
                            panel.set_future_projection(projection, cx);
                        }
                    }
                    Ok((_, Ok(_))) | Ok((_, Err(_))) | Err(_) => {
                        panel.set_future_projection(
                            ProxyFutureProjection::OutcomeUnknown {
                                host_id: host_id.clone(),
                            },
                            cx,
                        );
                        panel.set_operation_status(
                            request_id,
                            ProxyOperationStatus::OutcomeUnknown,
                            cx,
                        );
                    }
                });
                // When the future policy is updated in any of the Ports panels, the revisions of other individual panels will also be refreshed.
                root.refresh_proxy_panel(cx);
            });
        });
        task.detach();
    }

    /// Only scripts that can be reviewed are generated. Error messages are also limited to the original panel, forwarding, and shell dialects.
    ///
    /// @author kongweiguang
    fn start_proxy_script_review(
        &mut self,
        source: Entity<ProxyApplicationPanel>,
        request_id: u64,
        forward_id: String,
        shell_dialect: RemoteShellDialect,
        cx: &mut Context<Self>,
    ) {
        let current = source.read(cx).current_session().cloned();
        let Some(current) = current else {
            source.update(cx, |panel, cx| {
                panel.set_operation_status(request_id, ProxyOperationStatus::Cancelled, cx);
            });
            return;
        };
        let scope = ProxyCurrentScope {
            selected_host_id: source.read(cx).host_id().cloned(),
            host_id: current.host_id.clone(),
            forward_id: Some(forward_id.clone()),
            session_id: current.binding.session_id.clone(),
            owner: current.binding.owner.clone(),
        };
        if current.shell_dialect != shell_dialect
            || source.read(cx).selected_forward_id() != Some(forward_id.as_str())
            || !self.proxy_current_scope_matches(&source, &scope, cx)
        {
            source.update(cx, |panel, cx| {
                panel.set_operation_status(request_id, ProxyOperationStatus::Cancelled, cx);
            });
            return;
        }
        let Some(proxy) = self
            .services
            .operations
            .as_ref()
            .and_then(|operations| operations.terminal_proxy())
        else {
            self.status = Some(crate::locale::text(
                "代理服务不可用。",
                "Proxy service is unavailable.",
            ));
            cx.notify();
            source.update(cx, |panel, cx| {
                panel.set_operation_status(
                    request_id,
                    ProxyOperationStatus::Failed(crate::locale::text(
                        "代理服务不可用。",
                        "Proxy service is unavailable.",
                    )),
                    cx,
                );
            });
            return;
        };
        let cancellation = CancellationSlot::default();
        let ticket = self.proxy_runtime.begin(
            ProxyTaskKey::PanelRequest(source.entity_id(), request_id),
            Some(scope.clone()),
            Some(cancellation.clone()),
        );
        let executor = self.services.executor.clone();
        let cancellation_for_task = cancellation.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = executor
                .run(move |token| {
                    cancellation_for_task.install(token.clone());
                    async move {
                        if token.is_cancelled() {
                            return Err(AppError::cancelled("代理脚本审阅已取消"));
                        }
                        let result = proxy.reviewable_scripts(forward_id, shell_dialect).await;
                        if token.is_cancelled() {
                            return Err(AppError::cancelled("代理脚本审阅已取消"));
                        }
                        result
                    }
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root.proxy_runtime.is_current(&ticket) {
                    return;
                }
                root.proxy_runtime.finish(&ticket);
                if !root.proxy_panel_is_current(&source) {
                    root.resume_deferred_proxy_refresh(cx);
                    return;
                }
                let still_current = root.proxy_current_scope_matches(&source, &scope, cx);
                if still_current
                    && !cancellation.is_cancelled()
                    && let Err(error) = &result
                {
                    root.status = Some(error.public_message().to_owned().into());
                    cx.notify();
                }
                source.update(cx, |panel, cx| {
                    if !still_current {
                        panel.set_operation_status(request_id, ProxyOperationStatus::Cancelled, cx);
                    } else {
                        match result {
                            Ok(_script) if cancellation.is_cancelled() => panel
                                .set_operation_status(
                                    request_id,
                                    ProxyOperationStatus::Cancelled,
                                    cx,
                                ),
                            Ok(script) => panel.set_review_script(
                                request_id,
                                ProxyReviewScript {
                                    shell_dialect: script.shell_dialect,
                                    apply: script.apply_script,
                                    restore: script.restore_script,
                                },
                                cx,
                            ),
                            Err(error) => panel.set_operation_status(
                                request_id,
                                if cancellation.is_cancelled() {
                                    ProxyOperationStatus::Cancelled
                                } else {
                                    ProxyOperationStatus::Failed(
                                        error.public_message().to_owned().into(),
                                    )
                                },
                                cx,
                            ),
                        }
                    }
                });
                root.resume_deferred_proxy_refresh(cx);
            });
        });
        task.detach();
    }
}

#[cfg(test)]
#[path = "../../tests/unit/root_proxy_runtime.rs"]
mod tests;

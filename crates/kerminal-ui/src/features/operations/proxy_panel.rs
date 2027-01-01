//! The SOCKS proxy application controls the leaf node; it only consumes explicit snapshots and publishes the intention with the original binding to the Root.
//!
//! @author kongweiguang

use gpui_kit::{Context, EventEmitter, SharedString};
use kerminal_application::{operations::PortForwardSnapshot, sessions::UiSessionBinding};
use kerminal_domain::{
    connections::RemoteShellDialect,
    identity::{HostId, SessionId},
    operations::{ForwardKind, ForwardState},
    sessions::SessionOwner,
};

/// The terminal identity that is frozen when the snapshot is created; clicking the button will no longer trigger the query of the currently active tab.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProxyCurrentSession {
    pub host_id: HostId,
    pub binding: UiSessionBinding,
    pub availability: ProxyCurrentAvailability,
    pub application: ProxyCurrentApplication,
    /// Only from trusted metadata in a valid state; unknown dialects are not used as default values for profile scripts.
    pub shell_dialect: RemoteShellDialect,
}

/// It represents the last proxy response received in the current shell. Unknown results need to be refreshed by the Root before further processing can be performed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProxyCurrentApplication {
    NotApplied,
    Applied,
    OutcomeUnknown,
}

/// Known reasons why proxies cannot be applied to the current terminal. This helps prevent the UI from making assumptions based on screen content or active tabs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProxyCurrentAvailability {
    Ready,
    SessionNotReady,
    ShellIntegrationUnavailable,
    PromptNotReady,
    UnsupportedTarget,
}

/// Future policy only displays the read-back results at the application layer; the UI does not consider the tunnel startup or old scope metadata as being enabled.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProxyFutureProjection {
    Loading {
        host_id: HostId,
    },
    Ready {
        host_id: HostId,
        forward_id: Option<String>,
        revision: u64,
    },
    OutcomeUnknown {
        host_id: HostId,
    },
    Unavailable {
        host_id: Option<HostId>,
    },
}

/// These are user configuration scripts that have been generated at the application layer and can be reviewed manually. The panel only displays these scripts without any changes being made to the actual user configurations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProxyReviewScript {
    pub shell_dialect: RemoteShellDialect,
    pub apply: String,
    pub restore: String,
}

/// The application-layer receipts are mapped to the UI interface through the Root mapping mechanism. This includes detailed information about the terminal identity, ensuring that old requests do not contaminate the new panel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProxyCurrentOperationResult {
    pub forward_id: String,
    pub session_id: SessionId,
    pub session_generation: u64,
    pub outcome: ProxyCurrentResultOutcome,
    pub history: Option<ProxyHistoryResult>,
}

/// The categories used for current apply/restore operations correspond precisely to the semantics at the application layer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProxyCurrentResultOutcome {
    Applied,
    Restored,
    Failed { exit_code: i32 },
    OutcomeUnknown,
    NotApplied(ProxyUnavailableReason),
}

/// The command history is displayed separately, ensuring that false reports of failure to write historical data are not attributed to failures in the shell proxy application.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProxyHistoryResult {
    Recorded,
    NotSubmitted,
    Skipped(SharedString),
    Failed(SharedString),
    Unavailable,
}

/// The snapshot is a read-only projection that synchronizes with the leaves. All session bindings must come from the same runtime snapshot at the same time.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProxyPanelProjection {
    pub host_id: Option<HostId>,
    pub forwards: Vec<PortForwardSnapshot>,
    pub current_session: Option<ProxyCurrentSession>,
    pub future: ProxyFutureProjection,
}

impl Default for ProxyFutureProjection {
    /// Disables modification operations when read-back is required, rather than guessing whether it is not enabled or inheriting historical call intentions.
    fn default() -> Self {
        Self::Unavailable { host_id: None }
    }
}

/// The leaf only performs specific application operations; the Root holds a cancel token and calls the unified TerminalProxyApplication.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProxyPanelEvent {
    /// Local preconditions failed; no remote acknowledgment was received. The issue will be reported to Root for further assistance.
    OperationError {
        host_id: Option<HostId>,
        binding: Option<UiSessionBinding>,
        message: SharedString,
    },
    /// After the selected activity's SOCKS forwarding settings are changed, the Root user must recheck the tracking status of the current shell.
    SelectionChanged {
        host_id: Option<HostId>,
        forward_id: Option<String>,
    },
    ApplyCurrentRequested {
        request_id: u64,
        forward_id: String,
        binding: UiSessionBinding,
    },
    RestoreCurrentRequested {
        request_id: u64,
        forward_id: String,
        binding: UiSessionBinding,
    },
    ReconcileCurrentRequested {
        request_id: u64,
        forward_id: String,
        binding: UiSessionBinding,
    },
    SetFutureRequested {
        request_id: u64,
        host_id: HostId,
        expected_revision: u64,
        forward_id: Option<String>,
    },
    ReviewProfileScriptRequested {
        request_id: u64,
        forward_id: String,
        shell_dialect: RemoteShellDialect,
    },
    CancelRequested {
        request_id: u64,
    },
}

/// The receipt status is carefully categorized into “Not Applied” and “Submission Result Unknown”. In cases where the result is unknown, no automatic retries are initiated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProxyOperationStatus {
    Applying,
    Applied,
    NotApplied(ProxyUnavailableReason),
    OutcomeUnknown,
    Failed(SharedString),
    CancelRequested,
    Cancelled,
    FutureEnabled,
    FutureDisabled,
    ScriptReady,
    Restored,
    Reconciled,
}

/// It indicates the status of the proxy entry for read-only projection in the tunnel. Detailed asynchronous lifecycle information is still uniquely stored within this panel.
///
/// @author kongweiguang
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ProxyForwardActionState {
    pub busy: bool,
    pub current_enabled: bool,
    pub current_applied: bool,
    pub current_reason: Option<SharedString>,
    pub future_enabled: bool,
    pub future_active: bool,
    pub future_reason: Option<SharedString>,
    pub restore_current: bool,
    pub reconcile_current: bool,
    pub profile_script_enabled: bool,
    pub can_cancel: bool,
    pub cancel_requested: bool,
}

/// When a use case is not executed or the proxy application is rejected, the reason for the failure is displayed, allowing users to continue reviewing the security script.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProxyUnavailableReason {
    NoExplicitSession,
    SessionNotFound,
    SessionNotReady,
    SessionNotRunning,
    ShellIntegrationUnavailable,
    PromptNotReady,
    PromptNotEmpty,
    AlternateScreen,
    UnsupportedTarget,
    TargetNotSsh,
    HostMismatch,
    SessionBindingMismatch,
    InitialCommandPresent,
    UnsupportedShellDialect,
    ForwardUnavailable,
    ForwardNotFound,
    ForwardInactive,
    WrongForwardKind,
    NoProxyEndpoint,
    FutureIntegrationUnavailable,
    PolicyChanged,
    AttemptAlreadyProcessed,
    AlreadyApplied,
    AlreadyRestored,
    RestoreStateUnavailable,
    TrackingCapacityReached,
    OutcomeUnknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProxyOperationKind {
    ApplyCurrent,
    RestoreCurrent,
    ReconcileCurrent,
    SetFuture,
    ReviewScript,
}

#[derive(Clone, Debug)]
struct PendingProxyOperation {
    request_id: u64,
    kind: ProxyOperationKind,
    host_id: Option<HostId>,
    forward_name: String,
    forward_id: Option<String>,
    binding: Option<UiSessionBinding>,
    expected_revision: Option<u64>,
    desired_future_forward: Option<Option<String>>,
    cancellable: bool,
}

/// The complete objectives of each proxy operation, along with expected concurrency levels, are determined to prevent the context from being broken up during calls. It’s important to freeze this context together to ensure its integrity.
///
/// @author kongweiguang
struct ProxyOperationRequest {
    kind: ProxyOperationKind,
    host_id: Option<HostId>,
    forward_name: String,
    forward_id: Option<String>,
    binding: Option<UiSessionBinding>,
    expected_revision: Option<u64>,
    desired_future_forward: Option<Option<String>>,
    cancellable: bool,
}

/// The SOCKS control zone only stores the user-selected request IDs and feedback messages. It does not possess any resources related to SSH connections or port forwarding.
pub struct ProxyApplicationPanel {
    projection: ProxyPanelProjection,
    selected_forward_id: Option<String>,
    recovery_forward_id: Option<String>,
    pending: Option<PendingProxyOperation>,
    current_refreshing: bool,
    future_refreshing: bool,
    future_uncertain: bool,
    next_request_id: u64,
    last_status: Option<ProxyOperationStatus>,
    last_status_context: Option<(Option<HostId>, String)>,
    last_history_result: Option<ProxyHistoryResult>,
    review_script: Option<ProxyReviewScript>,
}

impl EventEmitter<ProxyPanelEvent> for ProxyApplicationPanel {}

impl ProxyApplicationPanel {
    /// The proxy result binding to the original window is being submitted or has not yet been verified. However, ordinary confirmed read-only snapshots can be recreated.
    ///
    /// @author kongweiguang
    pub(crate) fn window_transfer_blocked(&self) -> bool {
        self.pending.is_some()
            || self.future_uncertain
            || self.recovery_forward_id.is_some()
            || self.review_script.is_some()
    }

    /// The Profile script is only available to trusted shell implementations. Unknown implementations cannot be treated as POSIX-compliant.
    ///
    /// @author kongweiguang
    fn profile_script_supported(&self) -> bool {
        self.projection
            .current_session
            .as_ref()
            .is_some_and(|session| session.shell_dialect != RemoteShellDialect::Unknown)
    }

    /// Initialize as a read-only snapshot; the refresh flag is independent of projection, to avoid mistaking old values for current receipts.
    ///
    /// @author kongweiguang
    pub fn new(projection: ProxyPanelProjection) -> Self {
        let selected_forward_id = eligible_socks_forwards(&projection)
            .first()
            .map(|forward| forward.forward.id.clone());
        Self {
            projection,
            selected_forward_id,
            recovery_forward_id: None,
            pending: None,
            current_refreshing: false,
            future_refreshing: false,
            future_uncertain: false,
            next_request_id: 0,
            last_status: None,
            last_status_context: None,
            last_history_result: None,
            review_script: None,
        }
    }

    /// Synchronize the read-only snapshot and retain those that are still valid; do not use the original refresh state when crossing hosts or sessions.
    ///
    /// @author kongweiguang
    pub fn set_projection(&mut self, projection: ProxyPanelProjection, cx: &mut Context<Self>) {
        let previous_host_id = self.projection.host_id.clone();
        let previous_forward_id = self.selected_forward_id.clone();
        let binding_changed = self
            .projection
            .current_session
            .as_ref()
            .map(|session| &session.binding)
            != projection
                .current_session
                .as_ref()
                .map(|session| &session.binding);
        let visible_ids = eligible_socks_forwards(&projection)
            .into_iter()
            .map(|forward| forward.forward.id.as_str())
            .collect::<Vec<_>>();
        if self
            .selected_forward_id
            .as_deref()
            .is_none_or(|selected| !visible_ids.contains(&selected))
        {
            self.selected_forward_id = eligible_socks_forwards(&projection)
                .first()
                .map(|forward| forward.forward.id.clone());
        }
        if self.projection.host_id != projection.host_id || binding_changed {
            self.current_refreshing = false;
        }
        if self.projection.host_id != projection.host_id {
            self.future_refreshing = false;
            self.future_uncertain = false;
        }
        if self.projection.host_id != projection.host_id || binding_changed {
            self.recovery_forward_id = None;
            self.review_script = None;
            self.last_status = None;
            self.last_status_context = None;
            self.last_history_result = None;
        }
        self.projection = projection;
        if previous_host_id != self.projection.host_id
            || previous_forward_id != self.selected_forward_id
        {
            self.emit_selection_changed(cx);
        }
        cx.notify();
    }

    /// OperationsView only syncs the list of items that need to be processed. The list can be hidden when it is empty, but the session bindings for the asynchronous owners and Root remain effective.
    ///
    /// @author kongweiguang
    pub fn set_host_forwards(
        &mut self,
        host_id: Option<HostId>,
        forwards: Vec<PortForwardSnapshot>,
        cx: &mut Context<Self>,
    ) {
        let previous_host_id = self.projection.host_id.clone();
        let previous_forward_id = self.selected_forward_id.clone();
        if self.projection.host_id != host_id {
            self.current_refreshing = false;
            self.future_refreshing = false;
            self.future_uncertain = false;
            self.projection.current_session = None;
            self.recovery_forward_id = None;
            self.projection.future = ProxyFutureProjection::Unavailable {
                host_id: host_id.clone(),
            };
            self.review_script = None;
            self.last_status = None;
            self.last_status_context = None;
            self.last_history_result = None;
        }
        self.projection.host_id = host_id;
        self.projection.forwards = forwards;
        if self.selected_forward_id.as_deref().is_none_or(|selected| {
            !eligible_socks_forwards(&self.projection)
                .iter()
                .any(|forward| forward.forward.id == selected)
        }) {
            self.selected_forward_id = eligible_socks_forwards(&self.projection)
                .first()
                .map(|forward| forward.forward.id.clone());
        }
        if previous_host_id != self.projection.host_id
            || previous_forward_id != self.selected_forward_id
        {
            self.emit_selection_changed(cx);
        }
        cx.notify();
    }

    /// Return to the projection host. The Root uses it to read the future policies of the same host, and cannot borrow global connection options.
    pub fn host_id(&self) -> Option<&HostId> {
        self.projection.host_id.as_ref()
    }

    /// The current manual selection is made public. Root uses the same ID for reconciliation purposes. Users cannot use the first item in the list to replace their own selections.
    pub fn selected_forward_id(&self) -> Option<&str> {
        self.selected_forward_id.as_deref()
    }

    /// Returns the currently frozen UI binding. The Root component is used to reject any expired script review events.
    pub fn current_session(&self) -> Option<&ProxyCurrentSession> {
        self.projection.current_session.as_ref()
    }

    /// The Root can only use the original forwarding ID proven through read-back. Forwarding in a stopped state will not be re-inferred from the list.
    pub fn current_recovery_forward_id(&self) -> Option<&str> {
        self.recovery_forward_id.as_deref()
    }

    /// The display of qualifications is based on the last verified snapshot. Actions are disabled during reading to prevent the button from flashing when it is selected.
    ///
    /// @author kongweiguang
    pub(super) fn action_state_for_forward(&self, forward_id: &str) -> ProxyForwardActionState {
        let busy = self.is_busy();
        let forward = eligible_socks_forwards(&self.projection)
            .into_iter()
            .find(|forward| forward.forward.id == forward_id);
        let current_reason = match forward {
            None => Some(ProxyUnavailableReason::ForwardUnavailable),
            Some(_) => self
                .current_binding_for_forward(forward_id)
                .err()
                .or_else(|| {
                    self.projection
                        .current_session
                        .as_ref()
                        .filter(|session| session.application == ProxyCurrentApplication::Applied)
                        .map(|_| ProxyUnavailableReason::AlreadyApplied)
                }),
        };
        let current_reason = if busy {
            Some(crate::locale::text(
                "正在处理代理操作。",
                "A proxy operation is in progress.",
            ))
        } else {
            current_reason.map(unavailable_reason_text)
        };
        let current_enabled = !busy && current_reason.is_none();
        let (future_enabled, future_active, future_reason) =
            match (&self.projection.future, forward) {
                (
                    ProxyFutureProjection::Ready {
                        host_id,
                        forward_id: selected,
                        ..
                    },
                    Some(forward),
                ) if self.projection.host_id.as_ref() == Some(host_id)
                    && host_id == &forward.forward.config.host_id =>
                {
                    (
                        !busy && !self.future_uncertain,
                        selected.as_deref() == Some(forward_id),
                        if busy {
                            Some(crate::locale::text(
                                "正在处理代理操作。",
                                "A proxy operation is in progress.",
                            ))
                        } else if self.future_uncertain {
                            Some(crate::locale::text(
                                "后续代理设置读取失败，请刷新状态。",
                                "Future proxy settings could not be read. Refresh the status.",
                            ))
                        } else {
                            None
                        },
                    )
                }
                (ProxyFutureProjection::OutcomeUnknown { .. }, _) => (
                    false,
                    false,
                    Some(crate::locale::text(
                        "后续代理设置结果未知，请先刷新状态。",
                        "The future proxy setting is unknown. Refresh its status first.",
                    )),
                ),
                (ProxyFutureProjection::Loading { .. }, _) => (
                    false,
                    false,
                    Some(crate::locale::text(
                        "正在读取后续代理设置。",
                        "Loading future proxy settings.",
                    )),
                ),
                (ProxyFutureProjection::Unavailable { .. }, _) => (
                    false,
                    false,
                    Some(crate::locale::text(
                        "后续代理设置暂不可用。",
                        "Future proxy settings are unavailable.",
                    )),
                ),
                _ => (
                    false,
                    false,
                    Some(crate::locale::text(
                        "请启动活动的远端 SOCKS 隧道后再设置。",
                        "Start an active remote SOCKS tunnel before changing this setting.",
                    )),
                ),
            };
        let current_applied = self.recovery_forward_id.as_deref() == Some(forward_id)
            && self
                .projection
                .current_session
                .as_ref()
                .is_some_and(|session| session.application == ProxyCurrentApplication::Applied);
        let recovery_ready = self.recovery_forward_id.as_deref() == Some(forward_id)
            && self
                .projection
                .current_session
                .as_ref()
                .is_some_and(|session| session.availability == ProxyCurrentAvailability::Ready);
        let restore_current = recovery_ready && current_applied;
        let reconcile_current = recovery_ready
            && self
                .projection
                .current_session
                .as_ref()
                .is_some_and(|session| {
                    session.application == ProxyCurrentApplication::OutcomeUnknown
                });
        let profile_script_enabled = !busy
            && forward.is_some_and(|forward| {
                self.projection
                    .current_session
                    .as_ref()
                    .is_some_and(|session| {
                        session.host_id == forward.forward.config.host_id
                            && session.shell_dialect != RemoteShellDialect::Unknown
                    })
            });
        let can_cancel = self.can_cancel_operation();
        let cancel_requested = self.cancel_requested();

        ProxyForwardActionState {
            busy,
            current_enabled,
            current_applied,
            current_reason,
            future_enabled,
            future_active,
            future_reason,
            restore_current,
            reconcile_current,
            profile_script_enabled,
            can_cancel,
            cancel_requested,
        }
    }

    /// Determine whether there are any ongoing proxy operations that can be canceled together.
    ///
    /// @author kongweiguang
    pub(super) fn can_cancel_operation(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.cancellable)
    }

    /// Determine whether the current proxy operation has been canceled, to prevent double-clicking.
    ///
    /// @author kongweiguang
    pub(super) fn cancel_requested(&self) -> bool {
        matches!(
            self.last_status,
            Some(ProxyOperationStatus::CancelRequested)
        )
    }

    /// Return to the script that has been generated and reviewed in the Shell dialect, for display and copying in the right rail.
    ///
    /// @author kongweiguang
    pub(super) fn review_script(&self) -> Option<&ProxyReviewScript> {
        self.review_script.as_ref()
    }

    /// Both the read-back and write operations for the same panel require the use of the gate, but they will not change the confirmed displayed identity.
    ///
    /// @author kongweiguang
    pub(super) fn is_busy(&self) -> bool {
        self.pending.is_some() || self.current_refreshing || self.future_refreshing
    }

    /// Proxy transactions are only retained if the complete session binding is confirmed from the outside; sessions of unknown generation are immediately cleared.
    ///
    /// @author kongweiguang
    fn begin_current_refresh_state(
        &mut self,
        host_id: &HostId,
        binding: Option<&UiSessionBinding>,
    ) {
        if !self
            .projection
            .current_session
            .as_ref()
            .is_some_and(|session| &session.host_id == host_id && binding == Some(&session.binding))
        {
            self.projection.current_session = None;
            self.recovery_forward_id = None;
            self.review_script = None;
        }
        self.current_refreshing = true;
    }

    /// During the reading process, it maintains the known states of terminals of the same generation. At the same time, it prevents any expired operations from being added to the execution queue.
    ///
    /// @author kongweiguang
    pub(crate) fn begin_current_refresh(
        &mut self,
        host_id: &HostId,
        binding: Option<&UiSessionBinding>,
        cx: &mut Context<Self>,
    ) {
        self.begin_current_refresh_state(host_id, binding);
        cx.notify();
    }

    /// If the read-back fails for the same generation, only the transactions that can be confirmed by the latest service observations will be retained. The result is marked as unknown to allow explicit verification.
    ///
    /// @author kongweiguang
    fn finish_failed_current_refresh_state(
        &mut self,
        host_id: &HostId,
        binding: Option<&UiSessionBinding>,
    ) {
        let trusted = self.recovery_forward_id.is_some()
            && self
                .projection
                .current_session
                .as_ref()
                .is_some_and(|session| {
                    &session.host_id == host_id && binding == Some(&session.binding)
                });
        if trusted {
            if let Some(current) = self.projection.current_session.as_mut() {
                current.application = ProxyCurrentApplication::OutcomeUnknown;
            }
        } else {
            self.projection.current_session = None;
            self.recovery_forward_id = None;
        }
        self.review_script = None;
        self.current_refreshing = false;
    }

    /// The failure receipt retains information about previous transactions, but the old proxy status will not be marked as successful again.
    ///
    /// @author kongweiguang
    pub(crate) fn finish_failed_current_refresh(
        &mut self,
        host_id: &HostId,
        binding: Option<&UiSessionBinding>,
        cx: &mut Context<Self>,
    ) {
        self.finish_failed_current_refresh_state(host_id, binding);
        cx.notify();
    }

    /// The same host can only be marked for reading, and the previous policy should be retained. New hosts are not allowed to borrow the options and revisions of the old host.
    ///
    /// @author kongweiguang
    fn begin_future_refresh_state(&mut self, host_id: &HostId) {
        if !matches!(&self.projection.future,
            ProxyFutureProjection::Ready { host_id: current, .. }
                | ProxyFutureProjection::OutcomeUnknown { host_id: current }
                if current == host_id)
        {
            self.projection.future = ProxyFutureProjection::Loading {
                host_id: host_id.clone(),
            };
        }
        self.future_refreshing = true;
    }

    /// The future strategy for reading data is independent of the current terminal. No CAS requests are allowed until the refresh operation is completed.
    ///
    /// @author kongweiguang
    pub(crate) fn begin_future_refresh(&mut self, host_id: &HostId, cx: &mut Context<Self>) {
        self.begin_future_refresh_state(host_id);
        cx.notify();
    }

    /// Only policies confirmed by the host can be retained as historical selections. If a failure occurs, writing will be disabled until an authoritative read-back is performed.
    ///
    /// @author kongweiguang
    fn finish_failed_future_refresh_state(&mut self, host_id: &HostId) {
        self.future_refreshing = false;
        match &self.projection.future {
            ProxyFutureProjection::Ready {
                host_id: current, ..
            } if current == host_id => {
                self.future_uncertain = true;
            }
            ProxyFutureProjection::OutcomeUnknown { host_id: current } if current == host_id => {
                self.future_uncertain = false;
            }
            _ => {
                self.future_uncertain = false;
                self.projection.future = ProxyFutureProjection::Unavailable {
                    host_id: Some(host_id.clone()),
                };
            }
        }
    }

    /// Reading failed. The system does not support falsifying policies, and modifications based on older revisions are also not allowed.
    ///
    /// @author kongweiguang
    pub(crate) fn finish_failed_future_refresh(
        &mut self,
        host_id: &HostId,
        cx: &mut Context<Self>,
    ) {
        self.finish_failed_future_refresh_state(host_id);
        cx.notify();
    }

    /// During the period when the probe is skipped, Root retains the markers that need to be refreshed. After the operation ends, these markers are restored and read by the same entity.
    ///
    /// @author kongweiguang
    pub(crate) fn is_current_refreshing(&self) -> bool {
        self.current_refreshing
    }

    /// The Root synchronizes the complete binding and recovery ID after the read-back; the read gate is released only when the receipt is processed.
    ///
    /// @author kongweiguang
    pub fn set_current_session(
        &mut self,
        current_session: Option<ProxyCurrentSession>,
        recovery_forward_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.projection.current_session != current_session
            || self.recovery_forward_id != recovery_forward_id
        {
            self.review_script = None;
        }
        self.projection.current_session = current_session;
        self.recovery_forward_id = recovery_forward_id;
        self.current_refreshing = false;
        cx.notify();
    }

    /// The Root only updates the result corresponding to the current request number. Late acknowledgments will not overwrite the status of subsequent operations.
    pub fn set_operation_status(
        &mut self,
        request_id: u64,
        status: ProxyOperationStatus,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        if pending.request_id != request_id {
            return;
        }
        let pending = pending.clone();
        if matches!(
            &status,
            ProxyOperationStatus::Applying | ProxyOperationStatus::CancelRequested
        ) {
            self.last_status = Some(status);
        } else {
            self.last_status_context =
                Some((pending.host_id.clone(), pending.forward_name.clone()));
            if status == ProxyOperationStatus::OutcomeUnknown {
                self.mark_operation_outcome_unknown(&pending);
            }
            self.last_status = Some(status);
            self.pending = None;
        }
        cx.notify();
    }

    /// Complete application processes, restore data, or set the state to read-only. Keep separate historical records for each operation, to avoid overlapping of asynchronous status changes.
    ///
    /// @author kongweiguang
    pub fn finish_current_operation(
        &mut self,
        request_id: u64,
        status: ProxyOperationStatus,
        history: Option<ProxyHistoryResult>,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        if pending.request_id != request_id
            || !matches!(
                pending.kind,
                ProxyOperationKind::ApplyCurrent
                    | ProxyOperationKind::RestoreCurrent
                    | ProxyOperationKind::ReconcileCurrent
            )
        {
            return;
        }
        let pending = pending.clone();
        self.last_status_context = Some((pending.host_id.clone(), pending.forward_name.clone()));
        self.last_history_result = history;
        if status == ProxyOperationStatus::OutcomeUnknown {
            self.mark_operation_outcome_unknown(&pending);
        }
        self.last_status = Some(status);
        self.pending = None;
        cx.notify();
    }

    /// Only requests with a valid request ID, as well as those that match the requirements for forward and full session binding, will be accepted.
    ///
    /// If the identity mismatch is detected, it is considered an unknown result, and the busy state is released. It is also prohibited to write successful data from the old pane into the current session projection.
    pub fn set_current_result(
        &mut self,
        request_id: u64,
        result: ProxyCurrentOperationResult,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(pending) = self.pending.as_ref() else {
            return false;
        };
        if pending.request_id != request_id
            || !matches!(
                pending.kind,
                ProxyOperationKind::ApplyCurrent | ProxyOperationKind::RestoreCurrent
            )
        {
            return false;
        }
        let pending = pending.clone();
        self.last_status_context = Some((pending.host_id.clone(), pending.forward_name.clone()));
        if !pending_current_result_matches(&pending, &result)
            || !current_result_kind_matches(&pending, &result.outcome)
        {
            self.last_status = Some(ProxyOperationStatus::OutcomeUnknown);
            self.last_history_result = None;
            self.mark_current_application_unknown(&pending);
            self.pending = None;
            cx.notify();
            return true;
        }

        self.last_history_result = result.history;
        match result.outcome {
            ProxyCurrentResultOutcome::Applied => {
                self.last_status = Some(ProxyOperationStatus::Applied);
                self.update_current_application(&pending, ProxyCurrentApplication::Applied);
            }
            ProxyCurrentResultOutcome::Restored => {
                self.last_status = Some(ProxyOperationStatus::Restored);
                self.update_current_application(&pending, ProxyCurrentApplication::NotApplied);
            }
            ProxyCurrentResultOutcome::Failed { exit_code } => {
                self.last_status = Some(ProxyOperationStatus::Failed(crate::locale::text(
                    format!("终端返回退出码 {exit_code}。"),
                    format!("Terminal command exited with code {exit_code}."),
                )));
            }
            ProxyCurrentResultOutcome::OutcomeUnknown => {
                self.last_status = Some(ProxyOperationStatus::OutcomeUnknown);
                self.mark_current_application_unknown(&pending);
            }
            ProxyCurrentResultOutcome::NotApplied(reason) => {
                self.last_status = Some(ProxyOperationStatus::NotApplied(reason));
            }
        }
        self.pending = None;
        cx.notify();
        true
    }

    /// It only accepts the script responses related to the current manual requests, and these responses are stored in the UI for review or copying.
    pub fn set_review_script(
        &mut self,
        request_id: u64,
        script: ProxyReviewScript,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        if pending.request_id != request_id || pending.kind != ProxyOperationKind::ReviewScript {
            return;
        }
        if pending.host_id != self.projection.host_id {
            self.pending = None;
            cx.notify();
            return;
        }
        self.review_script = Some(script);
        self.last_status_context = Some((pending.host_id.clone(), pending.forward_name.clone()));
        self.last_status = Some(ProxyOperationStatus::ScriptReady);
        self.pending = None;
        cx.notify();
    }

    /// The policy replacement history has been verified. At the same time, read operations and access to gates in unknown states are disabled.
    ///
    /// @author kongweiguang
    fn set_future_projection_state(&mut self, future: ProxyFutureProjection) {
        self.projection.future = future;
        self.future_refreshing = false;
        self.future_uncertain = false;
    }

    /// Only the policy read-back from the original host is accepted, and the read gate is disabled. The old results are not transferred to the new host.
    ///
    /// @author kongweiguang
    pub fn set_future_projection(&mut self, future: ProxyFutureProjection, cx: &mut Context<Self>) {
        if future
            .host_id()
            .is_some_and(|host_id| self.projection.host_id.as_ref() != Some(host_id))
        {
            return;
        }
        self.set_future_projection_state(future);
        cx.notify();
    }

    /// Verify that the CAS reply revision of the Future policy matches the expected value. Only when the result is from the same host can the read gate be lifted.
    ///
    /// @author kongweiguang
    pub fn set_future_result(
        &mut self,
        request_id: u64,
        state: ProxyFutureProjection,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(pending) = self.pending.as_ref() else {
            return false;
        };
        if pending.request_id != request_id || pending.kind != ProxyOperationKind::SetFuture {
            return false;
        }
        let pending = pending.clone();
        let ProxyFutureProjection::Ready {
            host_id,
            forward_id,
            revision,
        } = &state
        else {
            return false;
        };
        let result_host_id = host_id.clone();
        let result_forward_id = forward_id.clone();
        let result_revision = *revision;
        if pending.host_id.as_ref() != Some(&result_host_id) {
            return false;
        }
        let result_matches = future_result_matches(
            &pending,
            &result_host_id,
            result_forward_id.as_deref(),
            result_revision,
        );
        self.last_status_context = Some((pending.host_id.clone(), pending.forward_name.clone()));
        if self.projection.host_id.as_ref() == Some(&result_host_id) {
            self.projection.future = state;
            self.future_refreshing = false;
            self.future_uncertain = false;
        }
        self.last_status = Some(if result_matches {
            if result_forward_id.is_some() {
                ProxyOperationStatus::FutureEnabled
            } else {
                ProxyOperationStatus::FutureDisabled
            }
        } else {
            ProxyOperationStatus::NotApplied(ProxyUnavailableReason::PolicyChanged)
        });
        self.pending = None;
        cx.notify();
        true
    }

    /// When the binding of the current session changes, the old script is no longer displayed as a recommended target.
    pub fn clear_review_script(&mut self, cx: &mut Context<Self>) {
        self.review_script = None;
        self.last_history_result = None;
        cx.notify();
    }

    /// Refreshing and requesting are mutually exclusive operations. The request ID allows the Root to ignore those late asynchronous acknowledgments from previous requests.
    ///
    /// @author kongweiguang
    fn begin_operation(&mut self, request: ProxyOperationRequest) -> Option<u64> {
        if self.is_busy()
            || (request.kind == ProxyOperationKind::SetFuture && self.future_uncertain)
        {
            return None;
        }
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        let request_id = self.next_request_id;
        self.last_status_context = Some((request.host_id.clone(), request.forward_name.clone()));
        self.pending = Some(PendingProxyOperation {
            request_id,
            kind: request.kind,
            host_id: request.host_id,
            forward_name: request.forward_name,
            forward_id: request.forward_id,
            binding: request.binding,
            expected_revision: request.expected_revision,
            desired_future_forward: request.desired_future_forward,
            cancellable: request.cancellable,
        });
        self.last_status = Some(ProxyOperationStatus::Applying);
        self.last_history_result = None;
        Some(request_id)
    }

    /// Cancel only requests the Root to stop the current application task; keep the busy state until the use case acknowledgment arrives.
    ///
    /// @author kongweiguang
    pub(super) fn request_cancel(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.pending.as_mut() else {
            return;
        };
        if !pending.cancellable
            || matches!(
                self.last_status,
                Some(ProxyOperationStatus::CancelRequested)
            )
        {
            return;
        }
        pending.cancellable = false;
        self.last_status = Some(ProxyOperationStatus::CancelRequested);
        cx.emit(ProxyPanelEvent::CancelRequested {
            request_id: pending.request_id,
        });
        cx.notify();
    }

    /// Users must choose to keep the selected forwarding rules active in the current configuration. Any previously stopped/failed forwarding rules cannot be resubmitted.
    fn selected_forward(&self) -> Option<&PortForwardSnapshot> {
        let selected = self.selected_forward_id.as_deref()?;
        eligible_socks_forwards(&self.projection)
            .into_iter()
            .find(|forward| forward.forward.id == selected)
    }

    /// The current Apply only carries the UiSessionBinding from the time of the snapshot capture. It is required to be compatible with the host’s SSH protocol, and the real shell integration must be available.
    fn current_binding_for_forward(
        &self,
        forward_id: &str,
    ) -> Result<UiSessionBinding, ProxyUnavailableReason> {
        let forward = eligible_socks_forwards(&self.projection)
            .into_iter()
            .find(|forward| forward.forward.id == forward_id)
            .ok_or(ProxyUnavailableReason::ForwardUnavailable)?;
        let current = self
            .projection
            .current_session
            .as_ref()
            .ok_or(ProxyUnavailableReason::NoExplicitSession)?;
        if current.host_id != forward.forward.config.host_id
            || self.projection.host_id.as_ref() != Some(&current.host_id)
            || !matches!(&current.binding.owner, SessionOwner::Ui { .. })
        {
            return Err(ProxyUnavailableReason::UnsupportedTarget);
        }
        if current.application == ProxyCurrentApplication::OutcomeUnknown {
            return Err(ProxyUnavailableReason::OutcomeUnknown);
        }
        match current.availability {
            ProxyCurrentAvailability::Ready => Ok(current.binding.clone()),
            ProxyCurrentAvailability::SessionNotReady => {
                Err(ProxyUnavailableReason::SessionNotReady)
            }
            ProxyCurrentAvailability::ShellIntegrationUnavailable => {
                Err(ProxyUnavailableReason::ShellIntegrationUnavailable)
            }
            ProxyCurrentAvailability::PromptNotReady => Err(ProxyUnavailableReason::PromptNotReady),
            ProxyCurrentAvailability::UnsupportedTarget => {
                Err(ProxyUnavailableReason::UnsupportedTarget)
            }
        }
    }

    /// The old selector interface still uses the same unified identity verification mechanism, preventing the drawing layer from making any inferences about the current forwarding situation.
    fn current_binding(&self) -> Result<UiSessionBinding, ProxyUnavailableReason> {
        let selected = self
            .selected_forward_id
            .as_deref()
            .ok_or(ProxyUnavailableReason::ForwardUnavailable)?;
        self.current_binding_for_forward(selected)
    }

    /// The restoration process will be performed by locating the original record, rather than using active forwarding mechanisms. It is also required that the status of the UI owner, host, generation, and prompt remains reliable.
    fn recovery_binding(
        &self,
        expected_application: ProxyCurrentApplication,
    ) -> Result<(String, HostId, UiSessionBinding), ProxyUnavailableReason> {
        let current = self
            .projection
            .current_session
            .as_ref()
            .ok_or(ProxyUnavailableReason::NoExplicitSession)?;
        let forward_id = self
            .recovery_forward_id
            .clone()
            .ok_or(ProxyUnavailableReason::RestoreStateUnavailable)?;
        if self.projection.host_id.as_ref() != Some(&current.host_id)
            || !matches!(&current.binding.owner, SessionOwner::Ui { .. })
        {
            return Err(ProxyUnavailableReason::UnsupportedTarget);
        }
        if current.application != expected_application {
            return Err(match expected_application {
                ProxyCurrentApplication::Applied => ProxyUnavailableReason::AlreadyRestored,
                ProxyCurrentApplication::OutcomeUnknown => ProxyUnavailableReason::OutcomeUnknown,
                ProxyCurrentApplication::NotApplied => ProxyUnavailableReason::AlreadyApplied,
            });
        }
        match current.availability {
            ProxyCurrentAvailability::Ready => {}
            ProxyCurrentAvailability::SessionNotReady => {
                return Err(ProxyUnavailableReason::SessionNotReady);
            }
            ProxyCurrentAvailability::ShellIntegrationUnavailable => {
                return Err(ProxyUnavailableReason::ShellIntegrationUnavailable);
            }
            ProxyCurrentAvailability::PromptNotReady => {
                return Err(ProxyUnavailableReason::PromptNotReady);
            }
            ProxyCurrentAvailability::UnsupportedTarget => {
                return Err(ProxyUnavailableReason::UnsupportedTarget);
            }
        }
        Ok((forward_id, current.host_id.clone(), current.binding.clone()))
    }

    /// Send clear forwarding targets and session binding information to Root. Do not read any data from the active pane during rendering.
    fn apply_to_current(&mut self, cx: &mut Context<Self>) {
        let Some(forward) = self.selected_forward().cloned() else {
            self.set_local_status(
                ProxyOperationStatus::NotApplied(ProxyUnavailableReason::ForwardUnavailable),
                cx,
            );
            return;
        };
        let binding = match self.current_binding() {
            Ok(binding) => binding,
            Err(reason) => {
                self.set_local_status(ProxyOperationStatus::NotApplied(reason), cx);
                return;
            }
        };
        if self
            .projection
            .current_session
            .as_ref()
            .is_some_and(|session| session.application == ProxyCurrentApplication::Applied)
        {
            self.set_local_status(
                ProxyOperationStatus::NotApplied(ProxyUnavailableReason::AlreadyApplied),
                cx,
            );
            return;
        }
        let Some(request_id) = self.begin_operation(ProxyOperationRequest {
            kind: ProxyOperationKind::ApplyCurrent,
            host_id: Some(forward.forward.config.host_id.clone()),
            forward_name: forward.forward.config.name.clone(),
            forward_id: Some(forward.forward.id.clone()),
            binding: Some(binding.clone()),
            expected_revision: None,
            desired_future_forward: None,
            cancellable: true,
        }) else {
            return;
        };
        cx.emit(ProxyPanelEvent::ApplyCurrentRequested {
            request_id,
            forward_id: forward.forward.id,
            binding,
        });
        cx.notify();
    }

    /// For internal operations, first bind the tunnel selected by the user, then reuse the original prompt, session generation, and request acknowledgment mechanisms.
    pub(super) fn apply_to_current_forward(&mut self, forward_id: String, cx: &mut Context<Self>) {
        self.select_forward(forward_id, cx);
        self.apply_to_current(cx);
    }

    /// Only the original record read-back is restored. It is not required that the original forwarding process remains active. This prevents loss of data during the termination of the tunnel.
    pub(super) fn restore_current(&mut self, cx: &mut Context<Self>) {
        let (forward_id, host_id, binding) =
            match self.recovery_binding(ProxyCurrentApplication::Applied) {
                Ok(target) => target,
                Err(reason) => {
                    self.set_local_status(ProxyOperationStatus::NotApplied(reason), cx);
                    return;
                }
            };
        let Some(request_id) = self.begin_operation(ProxyOperationRequest {
            kind: ProxyOperationKind::RestoreCurrent,
            host_id: Some(host_id),
            forward_name: format!("原转发 {forward_id}"),
            forward_id: Some(forward_id.clone()),
            binding: Some(binding.clone()),
            expected_revision: None,
            desired_future_forward: None,
            cancellable: true,
        }) else {
            return;
        };
        cx.emit(ProxyPanelEvent::RestoreCurrentRequested {
            request_id,
            forward_id,
            binding,
        });
        cx.notify();
    }

    /// In the unknown state, only read-only checks are performed on the original transaction. No recovery or new applications are initiated until the checks are completed.
    pub(super) fn reconcile_current(&mut self, cx: &mut Context<Self>) {
        let (forward_id, host_id, binding) =
            match self.recovery_binding(ProxyCurrentApplication::OutcomeUnknown) {
                Ok(target) => target,
                Err(reason) => {
                    self.set_local_status(ProxyOperationStatus::NotApplied(reason), cx);
                    return;
                }
            };
        let Some(request_id) = self.begin_operation(ProxyOperationRequest {
            kind: ProxyOperationKind::ReconcileCurrent,
            host_id: Some(host_id),
            forward_name: format!("核对原代理记录 {forward_id}"),
            forward_id: Some(forward_id.clone()),
            binding: Some(binding.clone()),
            expected_revision: None,
            desired_future_forward: None,
            cancellable: true,
        }) else {
            return;
        };
        cx.emit(ProxyPanelEvent::ReconcileCurrentRequested {
            request_id,
            forward_id,
            binding,
        });
        cx.notify();
    }

    /// When modifying the future application policy, please include the selected SOCKS forwarding option and the same host ID. Do not use the current tab as the target.
    fn toggle_future(&mut self, cx: &mut Context<Self>) {
        let Some(forward) = self.selected_forward().cloned() else {
            self.set_local_status(
                ProxyOperationStatus::NotApplied(ProxyUnavailableReason::ForwardUnavailable),
                cx,
            );
            return;
        };
        let host_id = forward.forward.config.host_id.clone();
        if self.projection.host_id.as_ref() != Some(&host_id) {
            self.set_local_status(
                ProxyOperationStatus::NotApplied(ProxyUnavailableReason::UnsupportedTarget),
                cx,
            );
            return;
        }
        let (revision, desired_forward) =
            match desired_future_target(&host_id, &forward.forward.id, &self.projection.future) {
                Ok(target) => target,
                Err(reason) => {
                    self.set_local_status(ProxyOperationStatus::NotApplied(reason), cx);
                    return;
                }
            };
        let Some(request_id) = self.begin_operation(ProxyOperationRequest {
            kind: ProxyOperationKind::SetFuture,
            host_id: Some(host_id.clone()),
            forward_name: forward.forward.config.name.clone(),
            forward_id: Some(forward.forward.id.clone()),
            binding: None,
            expected_revision: Some(revision),
            desired_future_forward: Some(desired_forward.clone()),
            cancellable: false,
        }) else {
            return;
        };
        cx.emit(ProxyPanelEvent::SetFutureRequested {
            request_id,
            host_id,
            expected_revision: revision,
            forward_id: desired_forward,
        });
        cx.notify();
    }

    /// Future policies will still be managed based on host revisions. Only when the row ID is explicitly selected, the original use case will be delegated.
    pub(super) fn toggle_future_for_forward(&mut self, forward_id: String, cx: &mut Context<Self>) {
        self.select_forward(forward_id, cx);
        self.toggle_future(cx);
    }

    /// From the tunnel menu, select “Shell dialect” to request the read-only configuration script. First, explicitly select the original tunnel, then reuse the original dialect for gate access.
    ///
    /// @author kongweiguang
    pub(super) fn request_profile_script_for_forward(
        &mut self,
        forward_id: String,
        cx: &mut Context<Self>,
    ) {
        self.select_forward(forward_id, cx);
        self.request_profile_script(cx);
    }

    /// Before requesting the generation of configuration examples, it is required that the same host has a trusted shell dialect; in the event of unknown situations, no fallback to POSIX will be used.
    fn request_profile_script(&mut self, cx: &mut Context<Self>) {
        let Some(forward) = self.selected_forward().cloned() else {
            self.set_local_status(
                ProxyOperationStatus::NotApplied(ProxyUnavailableReason::ForwardUnavailable),
                cx,
            );
            return;
        };
        let Some(current) = self.projection.current_session.as_ref() else {
            self.set_local_status(
                ProxyOperationStatus::NotApplied(ProxyUnavailableReason::NoExplicitSession),
                cx,
            );
            return;
        };
        if current.host_id != forward.forward.config.host_id {
            self.set_local_status(
                ProxyOperationStatus::NotApplied(ProxyUnavailableReason::UnsupportedTarget),
                cx,
            );
            return;
        }
        if current.shell_dialect == RemoteShellDialect::Unknown {
            self.set_local_status(
                ProxyOperationStatus::NotApplied(ProxyUnavailableReason::UnsupportedTarget),
                cx,
            );
            return;
        }
        let dialect = current.shell_dialect;
        let Some(request_id) = self.begin_operation(ProxyOperationRequest {
            kind: ProxyOperationKind::ReviewScript,
            host_id: Some(current.host_id.clone()),
            forward_name: forward.forward.config.name.clone(),
            forward_id: Some(forward.forward.id.clone()),
            binding: Some(current.binding.clone()),
            expected_revision: None,
            desired_future_forward: None,
            cancellable: true,
        }) else {
            return;
        };
        cx.emit(ProxyPanelEvent::ReviewProfileScriptRequested {
            request_id,
            forward_id: forward.forward.id.clone(),
            shell_dialect: dialect,
        });
        cx.notify();
    }

    /// The local rejection does not have a pending acknowledgment. Please bring the current identity certificate along with the Root certificate to prevent the message from being delivered to a new destination.
    ///
    /// @author kongweiguang
    fn set_local_status(&mut self, status: ProxyOperationStatus, cx: &mut Context<Self>) {
        if self.pending.is_none() {
            self.last_status_context = self.selected_forward().map(|forward| {
                (
                    Some(forward.forward.config.host_id.clone()),
                    forward.forward.config.name.clone(),
                )
            });
            if let Some(message) = proxy_status_error(&status) {
                cx.emit(ProxyPanelEvent::OperationError {
                    host_id: self.projection.host_id.clone(),
                    binding: self
                        .projection
                        .current_session
                        .as_ref()
                        .map(|session| session.binding.clone()),
                    message,
                });
            }
            self.last_status = Some(status);
            cx.notify();
        }
    }

    /// The selector and tunnel details interface share the same active SOCKS5 authentication mechanism. The old proxy_apply_scope field is not used for validation.
    /// @author kongweiguang
    pub(super) fn select_forward(&mut self, forward_id: String, cx: &mut Context<Self>) {
        if eligible_socks_forwards(&self.projection)
            .iter()
            .any(|forward| forward.forward.id == forward_id)
            && self.selected_forward_id.as_deref() != Some(forward_id.as_str())
        {
            self.selected_forward_id = Some(forward_id);
            self.review_script = None;
            self.last_status = None;
            self.last_status_context = None;
            self.emit_selection_changed(cx);
            cx.notify();
        }
    }

    /// Notify the Root to revert to the currently selected shell state only, to prevent accidentally binding the old forward state to the new selection.
    fn emit_selection_changed(&self, cx: &mut Context<Self>) {
        cx.emit(ProxyPanelEvent::SelectionChanged {
            host_id: self.projection.host_id.clone(),
            forward_id: self.selected_forward_id.clone(),
        });
    }

    /// The receipt is updated only for the current session projections that still point to the original binding, to avoid contaminating the new target after switching panes.
    fn update_current_application(
        &mut self,
        pending: &PendingProxyOperation,
        application: ProxyCurrentApplication,
    ) {
        let Some(binding) = pending.binding.as_ref() else {
            return;
        };
        if let Some(current) = self.projection.current_session.as_mut()
            && &current.binding == binding
        {
            current.application = application;
        }
    }

    /// The unknown result will lock the injection entry for the same session again, while the projections of other sessions remain unchanged.
    fn mark_current_application_unknown(&mut self, pending: &PendingProxyOperation) {
        self.update_current_application(pending, ProxyCurrentApplication::OutcomeUnknown);
    }

    /// When the application returns a generic unknown error, it locks the same operation target and waits for the Root to read the actual status again.
    ///
    /// @author kongweiguang
    fn mark_operation_outcome_unknown(&mut self, pending: &PendingProxyOperation) {
        match pending.kind {
            ProxyOperationKind::ApplyCurrent
            | ProxyOperationKind::RestoreCurrent
            | ProxyOperationKind::ReconcileCurrent => {
                self.mark_current_application_unknown(pending);
            }
            ProxyOperationKind::SetFuture => {
                if let Some(host_id) = pending.host_id.as_ref()
                    && self.projection.host_id.as_ref() == Some(host_id)
                {
                    self.projection.future = ProxyFutureProjection::OutcomeUnknown {
                        host_id: host_id.clone(),
                    };
                }
            }
            ProxyOperationKind::ReviewScript => {}
        }
    }
}

/// Only those failures or unconfirmed results are displayed as temporary alerts; successes and actively canceled cases are indicated by their current status.
///
/// @author kongweiguang
pub(crate) fn proxy_status_error(status: &ProxyOperationStatus) -> Option<SharedString> {
    match status {
        ProxyOperationStatus::NotApplied(reason) => Some(unavailable_reason_text(*reason)),
        ProxyOperationStatus::OutcomeUnknown => Some(crate::locale::text(
            "代理操作结果未知，请核对当前终端后再继续。",
            "The proxy result is unknown. Verify the current terminal before continuing.",
        )),
        ProxyOperationStatus::Failed(message) => Some(message.clone()),
        _ => None,
    }
}

/// Only those dynamic/remote forwarding mechanisms for the target host that are currently active and have returned SOCKS endpoints will be exposed.
fn eligible_socks_forwards(projection: &ProxyPanelProjection) -> Vec<&PortForwardSnapshot> {
    let Some(host_id) = projection.host_id.as_ref() else {
        return Vec::new();
    };
    projection
        .forwards
        .iter()
        .filter(|snapshot| {
            snapshot.forward.config.host_id == *host_id
                && matches!(
                    snapshot.forward.config.kind,
                    ForwardKind::Dynamic | ForwardKind::RemoteDynamic
                )
                && snapshot.forward.state == ForwardState::Active
                && snapshot.proxy_url.is_some()
        })
        .collect()
}

impl ProxyFutureProjection {
    /// Each asynchronous state carries the host identity, allowing late read-back after switching hosts to be discarded directly.
    fn host_id(&self) -> Option<&HostId> {
        match self {
            Self::Loading { host_id }
            | Self::Ready { host_id, .. }
            | Self::OutcomeUnknown { host_id } => Some(host_id),
            Self::Unavailable { host_id } => host_id.as_ref(),
        }
    }
}

/// The CAS used to generate the Future policy is being modified. For unknown/loaded states, generating revisions should be avoided, or default values should be used instead.
fn desired_future_target(
    host_id: &HostId,
    selected_forward_id: &str,
    projection: &ProxyFutureProjection,
) -> Result<(u64, Option<String>), ProxyUnavailableReason> {
    let ProxyFutureProjection::Ready {
        host_id: state_host_id,
        forward_id,
        revision,
    } = projection
    else {
        return Err(
            if matches!(projection, ProxyFutureProjection::OutcomeUnknown { .. }) {
                ProxyUnavailableReason::OutcomeUnknown
            } else {
                ProxyUnavailableReason::FutureIntegrationUnavailable
            },
        );
    };
    if state_host_id != host_id {
        return Err(ProxyUnavailableReason::FutureIntegrationUnavailable);
    }
    let desired = if forward_id.as_deref() == Some(selected_forward_id) {
        None
    } else {
        Some(selected_forward_id.to_owned())
    };
    Ok((*revision, desired))
}

/// Only applications that match exactly the requirements will be accepted. This helps prevent situations where different forwards or old versions of the application are mistakenly reported as successful.
fn pending_current_result_matches(
    pending: &PendingProxyOperation,
    result: &ProxyCurrentOperationResult,
) -> bool {
    pending.forward_id.as_deref() == Some(result.forward_id.as_str())
        && pending.binding.as_ref().is_some_and(|binding| {
            binding.session_id == result.session_id
                && binding.session_generation == result.session_generation
        })
}

/// Only those Future CAS responses that have been explicitly incremented by one and whose targets match the requests will be marked as successful.
fn future_result_matches(
    pending: &PendingProxyOperation,
    host_id: &HostId,
    forward_id: Option<&str>,
    revision: u64,
) -> bool {
    pending.kind == ProxyOperationKind::SetFuture
        && pending.host_id.as_ref() == Some(host_id)
        && pending
            .expected_revision
            .and_then(|expected| expected.checked_add(1))
            == Some(revision)
        && pending
            .desired_future_forward
            .as_ref()
            .is_some_and(|desired| desired.as_deref() == forward_id)
}

/// Only results corresponding to "Apply" will be considered successful, and results corresponding to "Restore" will also be considered successful.
fn current_result_kind_matches(
    pending: &PendingProxyOperation,
    outcome: &ProxyCurrentResultOutcome,
) -> bool {
    matches!(
        (&pending.kind, outcome),
        (
            ProxyOperationKind::ApplyCurrent,
            ProxyCurrentResultOutcome::Applied
        ) | (
            ProxyOperationKind::RestoreCurrent,
            ProxyCurrentResultOutcome::Restored
        ) | (_, ProxyCurrentResultOutcome::Failed { .. })
            | (_, ProxyCurrentResultOutcome::OutcomeUnknown)
            | (_, ProxyCurrentResultOutcome::NotApplied(_))
    )
}

#[path = "proxy_panel_render.rs"]
mod proxy_panel_render;

/// The filtering criteria should be verified again with the application, maintaining consistency. At the operational level, the old proxy scope will not be considered as valid options.
fn unavailable_reason_text(reason: ProxyUnavailableReason) -> SharedString {
    match reason {
        ProxyUnavailableReason::NoExplicitSession | ProxyUnavailableReason::SessionNotFound => {
            crate::locale::text(
                "没有明确的当前终端会话。",
                "No explicit current terminal session.",
            )
        }
        ProxyUnavailableReason::SessionNotReady | ProxyUnavailableReason::SessionNotRunning => {
            crate::locale::text(
                "当前 SSH 会话尚未就绪。",
                "The current SSH session is not ready.",
            )
        }
        ProxyUnavailableReason::ShellIntegrationUnavailable => crate::locale::text(
            "shell integration 未确认；可以审阅配置脚本或稍后重试。",
            "Shell integration is not confirmed. Review the profile script or retry later.",
        ),
        ProxyUnavailableReason::PromptNotReady => crate::locale::text(
            "终端当前没有可确认的命令提示符。",
            "The terminal has no confirmed command prompt.",
        ),
        ProxyUnavailableReason::PromptNotEmpty => crate::locale::text(
            "命令提示符中已有输入；请清空后再应用代理。",
            "The command prompt already contains input. Clear it before applying the proxy.",
        ),
        ProxyUnavailableReason::AlternateScreen => crate::locale::text(
            "终端正在使用备用屏幕，当前无法安全注入命令。",
            "The terminal is using the alternate screen, so command injection is unavailable.",
        ),
        ProxyUnavailableReason::UnsupportedTarget
        | ProxyUnavailableReason::TargetNotSsh
        | ProxyUnavailableReason::HostMismatch
        | ProxyUnavailableReason::SessionBindingMismatch
        | ProxyUnavailableReason::InitialCommandPresent
        | ProxyUnavailableReason::UnsupportedShellDialect => crate::locale::text(
            "目标不是当前同主机 SSH 终端。",
            "The target is not a same-host SSH terminal.",
        ),
        ProxyUnavailableReason::ForwardUnavailable
        | ProxyUnavailableReason::ForwardNotFound
        | ProxyUnavailableReason::ForwardInactive
        | ProxyUnavailableReason::WrongForwardKind
        | ProxyUnavailableReason::NoProxyEndpoint => crate::locale::text(
            "所选 SOCKS 转发已停止或不再可用。",
            "The selected SOCKS forward has stopped or is no longer available.",
        ),
        ProxyUnavailableReason::FutureIntegrationUnavailable => crate::locale::text(
            "后续终端代理策略当前不可用。",
            "Future terminal proxy policy is unavailable.",
        ),
        ProxyUnavailableReason::PolicyChanged => crate::locale::text(
            "后续终端代理策略已被其他操作修改；请重新读取后再选择。",
            "The future-terminal policy changed elsewhere. Refresh it before choosing again.",
        ),
        ProxyUnavailableReason::AttemptAlreadyProcessed => crate::locale::text(
            "此终端已经处理过该代理请求。",
            "This terminal has already processed the proxy request.",
        ),
        ProxyUnavailableReason::AlreadyApplied => crate::locale::text(
            "代理已经应用；请使用恢复操作后再重新应用。",
            "The proxy is already applied. Restore it before applying again.",
        ),
        ProxyUnavailableReason::AlreadyRestored
        | ProxyUnavailableReason::RestoreStateUnavailable => crate::locale::text(
            "当前终端没有待恢复的代理修改。",
            "The current terminal has no proxy change to restore.",
        ),
        ProxyUnavailableReason::TrackingCapacityReached => crate::locale::text(
            "代理状态跟踪容量已满；请先关闭或恢复已有操作。",
            "Proxy state tracking is full. Close or restore an existing operation first.",
        ),
        ProxyUnavailableReason::OutcomeUnknown => crate::locale::text(
            "上次操作结果未知；先刷新终端状态，不要重复发送。",
            "The previous result is unknown. Refresh terminal state before sending again.",
        ),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/operations_proxy_panel.rs"]
mod tests;

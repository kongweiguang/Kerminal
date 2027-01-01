//! Explicit proxy application use case: The current session is proven by the real OSC 133. Subsequent sessions are triggered only according to user policies.
//!
//! @author kongweiguang

mod policy;
mod reconciliation;
mod scripts;

use std::{sync::Arc, time::Duration};

use kerminal_domain::{
    commands::{CommandHistoryRecordRequest, CommandHistorySource, CommandHistoryTarget},
    connections::RemoteShellDialect,
    identity::{HostId, SessionId},
    operations::{ForwardKind, ForwardState},
    sessions::{SessionInfo, SessionLifecycle, SessionOwner, SessionTarget, SshSessionTarget},
};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use super::port_forward::{PortForwardService, PortForwardSnapshot};
use crate::{
    AppError, AppResult, PublicErrorCode,
    commands::CommandsService,
    sessions::{
        SessionChangeKind, SessionFilter, SessionService, ShellCommandOutcome, ShellCommandRequest,
        ShellCommandUnknownReason, TerminalCommandAvailability, TerminalCommandContext,
        TerminalCommandUnavailableReason, UiSessionBinding,
    },
};

pub use policy::FutureProxyPolicyStore;
use policy::{
    ApplicationReservation, FutureAttemptClaim, FutureAttemptKey, FutureAttemptRetryClaim,
    ProxyApplicationKey, ProxyApplicationResolution, StoredProxyApplication,
};
use reconciliation::ReconcileDecision;
pub use reconciliation::{TerminalProxyReconcileOutcome, TerminalProxyReconcileResult};

const SHELL_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const FUTURE_PROMPT_WAIT: Duration = Duration::from_secs(45);

/// The subsequent session strategy carries a revision to prevent outdated panels from overwriting the latest user choices.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FutureProxyApplyRequest {
    pub host_id: HostId,
    pub expected_revision: u64,
    /// `None` indicates that the user explicitly disabled this feature. The forwarding ID is only associated with this activity-related SOCKS listener.
    pub forward_id: Option<String>,
}

/// Each host has its own independent memory policy. The initial value of memory is zero, and forwarding is not enabled.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FutureProxyApplyState {
    pub host_id: HostId,
    pub revision: u64,
    pub forward_id: Option<String>,
}

/// The current terminal operation precisely binds one forwarding with one UI session generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CurrentTerminalProxyRequest {
    pub forward_id: String,
    pub binding: UiSessionBinding,
}

/// The applications and recovery scripts provided for users are generated only in memory, and do not modify the shell startup files.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewableProxyScript {
    pub shell_dialect: RemoteShellDialect,
    pub execution_context: ProxyScriptExecutionContext,
    pub apply_script: String,
    pub restore_script: String,
}

/// It is important to determine whether the script should run in the local shell or a remote shell. Avoid using the local listener as a remote proxy address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProxyScriptExecutionContext {
    LocalShell,
    RemoteShell,
}

/// Describe the targets or boundaries within which proxy script injections should be prevented, afin that the interface can accurately explain the reasons for such restrictions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalProxyUnavailableReason {
    ForwardNotFound,
    ForwardInactive,
    WrongForwardKind,
    NoProxyEndpoint,
    SessionNotFound,
    SessionNotRunning,
    SessionBindingMismatch,
    TargetNotSsh,
    HostMismatch,
    InitialCommandPresent,
    ShellIntegrationUnavailable,
    PromptNotReady,
    PromptNotEmpty,
    AlternateScreen,
    UnsupportedShellDialect,
    PolicyChanged,
    AttemptAlreadyProcessed,
    AlreadyApplied,
    RestoreStateUnavailable,
    TrackingCapacityReached,
}

/// The current terminal proxy results now distinguish between successful executions, failed executions, and those for which the outcome cannot be determined.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalProxyApplyOutcome {
    Applied,
    Restored,
    PartiallyRestored,
    Failed {
        exit_code: i32,
    },
    Unknown {
        reason: ShellCommandUnknownReason,
    },
    NotApplied {
        reason: TerminalProxyUnavailableReason,
    },
}

/// As a result, both the conclusions derived from shell execution and the status of existing command history are retained.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalProxyApplyResult {
    pub forward_id: String,
    pub session_id: SessionId,
    pub session_generation: u64,
    pub outcome: TerminalProxyApplyOutcome,
    pub history_recorded: Option<bool>,
    pub history_skip_reason: Option<String>,
    pub history_error_code: Option<PublicErrorCode>,
}

/// Save a clear representation of the subsequent proxy's intentions. The field is private and does not support cloning, thereby avoiding the need for UI reconstruction or repeated authorization attempts.
pub struct FutureProxyRetryIntent {
    host_id: HostId,
    binding: UiSessionBinding,
    key: FutureAttemptKey,
    capability: uuid::Uuid,
}

/// Retain the original application conclusions. Only carry the opaque one-time intent when the service confirms that the retry is safe.
pub struct FutureProxyAttemptResult {
    pub result: TerminalProxyApplyResult,
    pub retry_intent: Option<FutureProxyRetryIntent>,
}

impl TerminalProxyUnavailableReason {
    /// Only clear attempts to recover from the inability to use the prompt can be allowed. It is prohibited to infer potential side effects based on the displayed text.
    ///
    /// @author kongweiguang
    pub(super) const fn is_safe_future_retry(self) -> bool {
        matches!(
            self,
            Self::PromptNotReady | Self::PromptNotEmpty | Self::AlternateScreen
        )
    }
}

/// The private script binds the restored token with the corresponding forwarding address, ensuring that different callers do not accidentally use the same data for undo operations.
struct ProxyScripts {
    apply_script: String,
    restore_script: String,
}

/// The snapshot obtained from the same target check is transmitted together with the original binding. It does not hold an execution lease, and must be rechecked by the input gate before injection.
///
/// @author kongweiguang
struct ProxyCommandTarget<'a> {
    session: &'a SessionInfo,
    context: &'a TerminalCommandContext,
    binding: UiSessionBinding,
}

/// The current and subsequent proxy use cases reuse the unique session, historical data, and port forwarding services provided by the application.
#[derive(Clone)]
pub struct TerminalProxyApplication {
    commands: Arc<CommandsService>,
    sessions: Arc<dyn SessionService>,
    port_forwards: PortForwardService,
    future_policy: FutureProxyPolicyStore,
}

impl TerminalProxyApplication {
    /// Reuse the existing services at the assembly root to avoid creating parallel session directories or historical entries for proxy use cases.
    pub fn new(
        commands: Arc<CommandsService>,
        sessions: Arc<dyn SessionService>,
        port_forwards: PortForwardService,
        future_policy: FutureProxyPolicyStore,
    ) -> Self {
        Self {
            commands,
            sessions,
            port_forwards,
            future_policy,
        }
    }

    /// Pass the same policy status to the port forwarding service, so that subsequent applications can be canceled in case of stoppage or failure.
    pub fn future_policy_store(&self) -> FutureProxyPolicyStore {
        self.future_policy.clone()
    }

    /// Returns the current policy version of the host. The initial empty state means that no data is read from or written to the user configuration file.
    pub async fn future_state(&self, host_id: HostId) -> AppResult<FutureProxyApplyState> {
        Ok(self.future_policy.state(&host_id))
    }

    /// Only active dynamic forwarding related to the same host can be subject to explicit subsequent session policies.
    pub async fn set_future(
        &self,
        request: FutureProxyApplyRequest,
    ) -> AppResult<FutureProxyApplyState> {
        let host_id = request.host_id.clone();
        if let Some(forward_id) = request.forward_id.as_deref() {
            match self.port_forwards.get(forward_id).await {
                Some(snapshot) => match validate_remote_forward(&snapshot, &host_id) {
                    Ok(()) => {}
                    Err(reason) => return Err(forward_reason_error(reason)),
                },
                None => return Err(AppError::not_found("指定 SOCKS 转发不存在")),
            }
        }
        let forward_id = request.forward_id.clone();
        self.future_policy.set(request)?;
        if let Some(forward_id) = forward_id {
            // The forward can stop between the first read and the policy write. Re-read after
            // committing the CAS; stop hooks share this store, so either this check or the stop
            // hook removes a stale policy before it can trigger a later session.
            let still_usable = self
                .port_forwards
                .get(&forward_id)
                .await
                .is_some_and(|snapshot| validate_remote_forward(&snapshot, &host_id).is_ok());
            if !still_usable {
                self.future_policy.cancel_by_forward(&forward_id);
                return Err(AppError::conflict("SOCKS 转发在保存后续策略时已停止"));
            }
        }
        Ok(self.future_policy.state(&host_id))
    }

    /// Only the exact session generation is used to verify the unique original record. The result does not include token or environment backup values, and the script will never be replayed.
    ///
    /// @author kongweiguang
    pub async fn reconcile_unique_current_application(
        &self,
        binding: UiSessionBinding,
        cancellation: CancellationToken,
    ) -> AppResult<Option<TerminalProxyReconcileResult>> {
        let Some(forward_id) = self
            .future_policy
            .unique_application_forward_id(&binding.session_id, binding.session_generation)?
        else {
            return Ok(None);
        };
        let result = self
            .reconcile_current(
                CurrentTerminalProxyRequest {
                    forward_id,
                    binding,
                },
                cancellation,
            )
            .await?;
        if result.outcome == TerminalProxyReconcileOutcome::NoTrackedState {
            return Ok(None);
        }
        Ok(Some(result))
    }

    /// Proxy variables are applied only to the verified empty prompt sessions that are precisely visible, while the original bindings remain intact for rechecking by the input gate.
    ///
    /// @author kongweiguang
    pub async fn apply_current(
        &self,
        request: CurrentTerminalProxyRequest,
        cancellation: CancellationToken,
    ) -> AppResult<TerminalProxyApplyResult> {
        let forward_id = request.forward_id.clone();
        let session_id = request.binding.session_id.clone();
        let generation = request.binding.session_generation;
        let snapshot = match self.port_forwards.get(&forward_id).await {
            Some(snapshot) => snapshot,
            None => {
                return Ok(not_applied(
                    forward_id,
                    session_id,
                    generation,
                    TerminalProxyUnavailableReason::ForwardNotFound,
                ));
            }
        };
        let host_id = match validate_forward_result(&snapshot) {
            Ok(host_id) => host_id,
            Err(reason) => return Ok(not_applied(forward_id, session_id, generation, reason)),
        };
        let (session, context) = match self
            .inspect_binding(&request.binding, Some(&host_id))
            .await?
        {
            Ok(pair) => pair,
            Err(reason) => return Ok(not_applied(forward_id, session_id, generation, reason)),
        };
        if let Some(reason) = clean_prompt_reason(&context) {
            return Ok(not_applied(forward_id, session_id, generation, reason));
        }
        let proxy_url = match snapshot.proxy_url.as_deref() {
            Some(proxy_url) => proxy_url,
            None => {
                return Ok(not_applied(
                    forward_id,
                    session_id,
                    generation,
                    TerminalProxyUnavailableReason::NoProxyEndpoint,
                ));
            }
        };
        self.execute_apply(
            ProxyCommandTarget {
                session: &session,
                context: &context,
                binding: request.binding,
            },
            forward_id,
            proxy_url,
            cancellation,
            None,
        )
        .await
    }

    /// Only variables that still equal the values written by this application will be restored. The original snapshot is reserved for read-back verification after the process is completed, to ensure that users can make further modifications later.
    ///
    /// @author kongweiguang
    pub async fn restore_current(
        &self,
        request: CurrentTerminalProxyRequest,
        cancellation: CancellationToken,
    ) -> AppResult<TerminalProxyApplyResult> {
        let forward_id = request.forward_id.clone();
        let session_id = request.binding.session_id.clone();
        let generation = request.binding.session_generation;
        let (session, context) = match self.inspect_binding(&request.binding, None).await? {
            Ok(pair) => pair,
            Err(reason) => return Ok(not_applied(forward_id, session_id, generation, reason)),
        };
        if let Some(reason) = clean_prompt_reason(&context) {
            return Ok(not_applied(forward_id, session_id, generation, reason));
        }
        let key = ProxyApplicationKey {
            session_id: session_id.clone(),
            session_generation: generation,
            forward_id: forward_id.clone(),
        };
        let Some(application) = self.future_policy.begin_restore(&key) else {
            return Ok(not_applied(
                forward_id,
                session_id,
                generation,
                TerminalProxyUnavailableReason::RestoreStateUnavailable,
            ));
        };
        let scripts = match scripts::build_scripts(
            &application.proxy_url,
            application.dialect,
            &application.token,
        ) {
            Ok(scripts) => scripts,
            Err(error) => {
                self.future_policy
                    .resolve_application(&key, ProxyApplicationResolution::ReadyToRestore);
                return Err(error);
            }
        };
        let binding = request.binding.clone();
        let result = self
            .execute_script(
                ProxyCommandTarget {
                    session: &session,
                    context: &context,
                    binding: binding.clone(),
                },
                forward_id.clone(),
                scripts.restore_script,
                ProxyAction::Restore,
                cancellation.clone(),
                None,
            )
            .await;
        match result {
            Ok(mut result) => match result.outcome.clone() {
                TerminalProxyApplyOutcome::Restored => {
                    let verification = self
                        .verify_restore(&session, &context, &binding, &application, cancellation)
                        .await;
                    match verification {
                        Ok(ReconcileDecision::Remove(TerminalProxyReconcileOutcome::Restored)) => {
                            self.future_policy
                                .resolve_application(&key, ProxyApplicationResolution::Remove);
                        }
                        Ok(ReconcileDecision::Remove(
                            TerminalProxyReconcileOutcome::PartiallyRestored,
                        )) => {
                            result.outcome = TerminalProxyApplyOutcome::PartiallyRestored;
                            self.future_policy
                                .resolve_application(&key, ProxyApplicationResolution::Remove);
                        }
                        Ok(ReconcileDecision::Remove(
                            TerminalProxyReconcileOutcome::NotApplied,
                        )) => {
                            result.outcome = TerminalProxyApplyOutcome::NotApplied {
                                reason: TerminalProxyUnavailableReason::RestoreStateUnavailable,
                            };
                            self.future_policy
                                .resolve_application(&key, ProxyApplicationResolution::Remove);
                        }
                        Ok(ReconcileDecision::Remove(_)) => {
                            result.outcome = TerminalProxyApplyOutcome::Unknown {
                                reason: ShellCommandUnknownReason::MissingCompletion,
                            };
                            self.future_policy.resolve_application(
                                &key,
                                ProxyApplicationResolution::NeedsReconciliation,
                            );
                        }
                        Ok(ReconcileDecision::Keep(
                            TerminalProxyReconcileOutcome::Applied
                            | TerminalProxyReconcileOutcome::AppliedWithChanges,
                        )) => {
                            result.outcome = TerminalProxyApplyOutcome::Unknown {
                                reason: ShellCommandUnknownReason::MissingCompletion,
                            };
                            // The exit marker and readback disagree about restoration; require
                            // a separate reconciliation action before exposing restore again.
                            self.future_policy.resolve_application(
                                &key,
                                ProxyApplicationResolution::NeedsReconciliation,
                            );
                        }
                        Ok(ReconcileDecision::Keep(outcome)) => {
                            result.outcome = outcome_as_apply_unknown(outcome);
                            self.future_policy.resolve_application(
                                &key,
                                ProxyApplicationResolution::NeedsReconciliation,
                            );
                        }
                        Err(error) => {
                            self.future_policy.resolve_application(
                                &key,
                                ProxyApplicationResolution::NeedsReconciliation,
                            );
                            return Err(error);
                        }
                    }
                    Ok(result)
                }
                TerminalProxyApplyOutcome::Unknown { .. }
                | TerminalProxyApplyOutcome::Failed { .. } => {
                    self.future_policy
                        .resolve_application(&key, ProxyApplicationResolution::NeedsReconciliation);
                    Ok(result)
                }
                TerminalProxyApplyOutcome::NotApplied { .. } => {
                    self.future_policy
                        .resolve_application(&key, ProxyApplicationResolution::ReadyToRestore);
                    Ok(result)
                }
                TerminalProxyApplyOutcome::Applied
                | TerminalProxyApplyOutcome::PartiallyRestored => {
                    self.future_policy
                        .resolve_application(&key, ProxyApplicationResolution::NeedsReconciliation);
                    result.outcome = TerminalProxyApplyOutcome::Unknown {
                        reason: ShellCommandUnknownReason::MissingCompletion,
                    };
                    Ok(result)
                }
            },
            Err(error) => {
                self.future_policy
                    .resolve_application(&key, ProxyApplicationResolution::NeedsReconciliation);
                Err(error)
            }
        }
    }

    /// It applies the host policies explicitly set by users for newly created UI SSH session applications, and issues one-time intents for failed secure prompt operations.
    ///
    /// @author kongweiguang
    pub async fn on_ui_session_ready(
        &self,
        binding: UiSessionBinding,
        cancellation: CancellationToken,
    ) -> AppResult<Option<FutureProxyAttemptResult>> {
        let session_id = binding.session_id.clone();
        let session = match self.session_info(&session_id).await? {
            Some(session) => session,
            None => return Ok(None),
        };
        if !matches!(binding.owner, SessionOwner::Ui { .. }) || session.owner != binding.owner {
            return Ok(None);
        }
        let (host_id, initial_command_present) = match &session.target {
            SessionTarget::Ssh(SshSessionTarget {
                host_id, command, ..
            }) => (host_id.clone(), command.is_some()),
            _ => return Ok(None),
        };
        let policy = self.future_policy.state(&host_id);
        let Some(forward_id) = policy.forward_id.clone() else {
            return Ok(None);
        };
        let key = FutureAttemptKey {
            session_id: session_id.clone(),
            session_generation: binding.session_generation,
            policy_revision: policy.revision,
            forward_id: forward_id.clone(),
        };
        let attempt_cancel =
            match self
                .future_policy
                .claim_attempt(&host_id, &forward_id, key.clone())
            {
                Ok(cancel) => cancel,
                Err(FutureAttemptClaim::PolicyChanged) => {
                    return Ok(Some(FutureProxyAttemptResult {
                        result: not_applied(
                            forward_id,
                            session_id,
                            binding.session_generation,
                            TerminalProxyUnavailableReason::PolicyChanged,
                        ),
                        retry_intent: None,
                    }));
                }
                Err(FutureAttemptClaim::AlreadyProcessed) => {
                    return Ok(Some(FutureProxyAttemptResult {
                        result: not_applied(
                            forward_id,
                            session_id,
                            binding.session_generation,
                            TerminalProxyUnavailableReason::AttemptAlreadyProcessed,
                        ),
                        retry_intent: None,
                    }));
                }
                Err(FutureAttemptClaim::TrackingCapacityReached) => {
                    return Ok(Some(FutureProxyAttemptResult {
                        result: not_applied(
                            forward_id,
                            session_id,
                            binding.session_generation,
                            TerminalProxyUnavailableReason::TrackingCapacityReached,
                        ),
                        retry_intent: None,
                    }));
                }
            };
        let operation_result = if initial_command_present {
            Ok(not_applied(
                forward_id.clone(),
                session_id.clone(),
                binding.session_generation,
                TerminalProxyUnavailableReason::InitialCommandPresent,
            ))
        } else {
            self.apply_future_once(
                binding.clone(),
                host_id.clone(),
                forward_id,
                key.clone(),
                attempt_cancel,
                cancellation.clone(),
            )
            .await
        };
        let retry_reason = operation_result
            .as_ref()
            .ok()
            .and_then(retryable_prompt_reason);
        let capability = self.future_policy.finish_attempt(
            &host_id,
            &key,
            retry_reason,
            cancellation.is_cancelled(),
        );
        let result = operation_result?;
        let retry_intent = capability.map(|capability| FutureProxyRetryIntent {
            host_id,
            binding,
            key,
            capability,
        });
        Ok(Some(FutureProxyAttemptResult {
            result,
            retry_intent,
        }))
    }

    /// Consume the old intentions issued by the service; targets and policies are always derived from this intention, without falling back to the current active pane.
    ///
    /// @author kongweiguang
    pub async fn retry_not_applied(
        &self,
        intent: FutureProxyRetryIntent,
        cancellation: CancellationToken,
    ) -> AppResult<FutureProxyAttemptResult> {
        let FutureProxyRetryIntent {
            host_id,
            binding,
            key,
            capability,
        } = intent;
        if key.session_id != binding.session_id
            || key.session_generation != binding.session_generation
        {
            return Err(AppError::conflict("代理重试意图与原终端绑定不一致"));
        }
        let attempt_cancel = self
            .future_policy
            .begin_retry(&host_id, &key, capability)
            .map_err(future_retry_claim_error)?;
        let operation_result = self
            .apply_future_once(
                binding.clone(),
                host_id.clone(),
                key.forward_id.clone(),
                key.clone(),
                attempt_cancel,
                cancellation.clone(),
            )
            .await;
        let retry_reason = operation_result
            .as_ref()
            .ok()
            .and_then(retryable_prompt_reason);
        let next_capability = self.future_policy.finish_attempt(
            &host_id,
            &key,
            retry_reason,
            cancellation.is_cancelled(),
        );
        let result = operation_result?;
        let retry_intent = next_capability.map(|capability| FutureProxyRetryIntent {
            host_id,
            binding,
            key,
            capability,
        });
        Ok(FutureProxyAttemptResult {
            result,
            retry_intent,
        })
    }

    /// Returns a copyable script for users to review, without modifying the profile, session, or any remote environment.
    pub async fn reviewable_scripts(
        &self,
        forward_id: String,
        shell_dialect: RemoteShellDialect,
    ) -> AppResult<ReviewableProxyScript> {
        let snapshot = self
            .port_forwards
            .get(&forward_id)
            .await
            .ok_or_else(|| AppError::not_found("指定 SOCKS 转发不存在"))?;
        validate_reviewable_forward(&snapshot, &snapshot.forward.config.host_id)
            .map_err(forward_reason_error)?;
        let proxy_url = snapshot
            .proxy_url
            .as_deref()
            .ok_or_else(|| AppError::capability_not_supported("SOCKS proxy endpoint"))?;
        let execution_context = proxy_script_execution_context(&snapshot.forward.config.kind)
            .map_err(forward_reason_error)?;
        let token = uuid::Uuid::new_v4().simple().to_string();
        let scripts = scripts::build_scripts(proxy_url, shell_dialect, &token)?;
        Ok(ReviewableProxyScript {
            shell_dialect,
            execution_context,
            apply_script: scripts.apply_script,
            restore_script: scripts.restore_script,
        })
    }

    /// Wait for the verified empty prompt within a bounded period, and then execute the policy action again for the same session generation.
    ///
    /// @author kongweiguang
    async fn apply_future_once(
        &self,
        binding: UiSessionBinding,
        host_id: HostId,
        forward_id: String,
        attempt_key: FutureAttemptKey,
        attempt_cancel: CancellationToken,
        cancellation: CancellationToken,
    ) -> AppResult<TerminalProxyApplyResult> {
        let session_id = binding.session_id.clone();
        let generation = binding.session_generation;
        let snapshot = match self.port_forwards.get(&forward_id).await {
            Some(snapshot) => snapshot,
            None => {
                return Ok(not_applied(
                    forward_id,
                    session_id,
                    generation,
                    TerminalProxyUnavailableReason::ForwardNotFound,
                ));
            }
        };
        if let Err(reason) = validate_remote_forward(&snapshot, &host_id) {
            return Ok(not_applied(forward_id, session_id, generation, reason));
        }
        let deadline = Instant::now() + FUTURE_PROMPT_WAIT;
        let (session, context) = match self
            .wait_for_clean_prompt(
                &binding,
                &host_id,
                &attempt_key,
                &attempt_cancel,
                &cancellation,
                deadline,
            )
            .await?
        {
            Ok(pair) => pair,
            Err(reason) => return Ok(not_applied(forward_id, session_id, generation, reason)),
        };
        let proxy_url = match snapshot.proxy_url.as_deref() {
            Some(proxy_url) => proxy_url,
            None => {
                return Ok(not_applied(
                    forward_id,
                    session_id,
                    generation,
                    TerminalProxyUnavailableReason::NoProxyEndpoint,
                ));
            }
        };
        self.execute_apply(
            ProxyCommandTarget {
                session: &session,
                context: &context,
                binding,
            },
            forward_id,
            proxy_url,
            cancellation,
            Some(attempt_cancel),
        )
        .await
    }

    /// Subscribe first, then check the status. This ensures that any prompts or events that occur during the initial read process are not overlooked.
    async fn wait_for_clean_prompt(
        &self,
        binding: &UiSessionBinding,
        host_id: &HostId,
        attempt_key: &FutureAttemptKey,
        attempt_cancel: &CancellationToken,
        cancellation: &CancellationToken,
        deadline: Instant,
    ) -> AppResult<Result<(SessionInfo, TerminalCommandContext), TerminalProxyUnavailableReason>>
    {
        let mut subscription = self.sessions.subscribe(binding.session_id.clone()).await?;
        loop {
            if cancellation.is_cancelled() || attempt_cancel.is_cancelled() {
                return Ok(Err(TerminalProxyUnavailableReason::PolicyChanged));
            }
            if !self.future_policy.policy_is_current(
                host_id,
                attempt_key.policy_revision,
                attempt_key,
            ) {
                return Ok(Err(TerminalProxyUnavailableReason::PolicyChanged));
            }
            let Some(session) = self.session_info(&binding.session_id).await? else {
                return Ok(Err(TerminalProxyUnavailableReason::SessionNotFound));
            };
            if let Some(reason) = validate_session_target(&session, binding, Some(host_id)) {
                return Ok(Err(reason));
            }
            let context = match self
                .sessions
                .terminal_command_context(binding.session_id.clone())
                .await
            {
                Ok(context) => context,
                Err(error)
                    if matches!(
                        error.public_code(),
                        PublicErrorCode::CapabilityNotSupported | PublicErrorCode::Unsupported
                    ) =>
                {
                    return Ok(Err(
                        TerminalProxyUnavailableReason::ShellIntegrationUnavailable,
                    ));
                }
                Err(error) => return Err(error),
            };
            if context.session_generation != binding.session_generation
                || context.owner != binding.owner
            {
                return Ok(Err(TerminalProxyUnavailableReason::SessionBindingMismatch));
            }
            let last_reason = if let Some(reason) = clean_prompt_reason(&context) {
                if matches!(
                    reason,
                    TerminalProxyUnavailableReason::UnsupportedShellDialect
                        | TerminalProxyUnavailableReason::ShellIntegrationUnavailable
                        | TerminalProxyUnavailableReason::SessionNotRunning
                        | TerminalProxyUnavailableReason::SessionBindingMismatch
                ) {
                    return Ok(Err(reason));
                }
                reason
            } else {
                return Ok(Ok((session, context)));
            };
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Ok(Err(TerminalProxyUnavailableReason::PolicyChanged)),
                _ = attempt_cancel.cancelled() => return Ok(Err(TerminalProxyUnavailableReason::PolicyChanged)),
                _ = sleep_until(deadline) => return Ok(Err(last_reason)),
                change = subscription.recv(cancellation) => {
                    match change {
                        Ok(Some(change)) if change.kind == SessionChangeKind::Closed => {
                            return Ok(Err(TerminalProxyUnavailableReason::SessionNotRunning));
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => return Ok(Err(TerminalProxyUnavailableReason::SessionNotRunning)),
                        Err(error) if error.public_code() == PublicErrorCode::Cancelled => {
                            return Ok(Err(TerminalProxyUnavailableReason::PolicyChanged));
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
        }
    }

    /// Before constructing the shell command, it is necessary to verify the precise target, owner, and generation.
    async fn inspect_binding(
        &self,
        binding: &UiSessionBinding,
        expected_host: Option<&HostId>,
    ) -> AppResult<Result<(SessionInfo, TerminalCommandContext), TerminalProxyUnavailableReason>>
    {
        let Some(session) = self.session_info(&binding.session_id).await? else {
            return Ok(Err(TerminalProxyUnavailableReason::SessionNotFound));
        };
        if let Some(reason) = validate_session_target(&session, binding, expected_host) {
            return Ok(Err(reason));
        }
        let context = match self
            .sessions
            .terminal_command_context(binding.session_id.clone())
            .await
        {
            Ok(context) => context,
            Err(error)
                if matches!(
                    error.public_code(),
                    PublicErrorCode::CapabilityNotSupported | PublicErrorCode::Unsupported
                ) =>
            {
                return Ok(Err(
                    TerminalProxyUnavailableReason::ShellIntegrationUnavailable,
                ));
            }
            Err(error) => return Err(error),
        };
        if context.session_id != binding.session_id
            || context.owner != binding.owner
            || context.session_generation != binding.session_generation
        {
            return Ok(Err(TerminalProxyUnavailableReason::SessionBindingMismatch));
        }
        Ok(Ok((session, context)))
    }

    /// Query by ID from the unique session directory, instead of guessing the target from the current active panel.
    async fn session_info(&self, session_id: &SessionId) -> AppResult<Option<SessionInfo>> {
        Ok(self
            .sessions
            .list(SessionFilter::default())
            .await?
            .into_iter()
            .find(|session| &session.session_id == session_id))
    }

    /// Reserve recovery information before executing the shell commands, and update the status based on the actual results of OSC 133.
    ///
    /// @author kongweiguang
    async fn execute_apply(
        &self,
        target: ProxyCommandTarget<'_>,
        forward_id: String,
        proxy_url: &str,
        cancellation: CancellationToken,
        policy_cancellation: Option<CancellationToken>,
    ) -> AppResult<TerminalProxyApplyResult> {
        let session = target.session;
        let context = target.context;
        let token = uuid::Uuid::new_v4().simple().to_string();
        let scripts = scripts::build_scripts(proxy_url, context.shell_dialect, &token)?;
        let key = ProxyApplicationKey {
            session_id: session.session_id.clone(),
            session_generation: context.session_generation,
            forward_id: forward_id.clone(),
        };
        match self.future_policy.reserve_application(
            key.clone(),
            StoredProxyApplication {
                token,
                proxy_url: proxy_url.to_owned(),
                dialect: context.shell_dialect,
            },
        ) {
            ApplicationReservation::Reserved => {}
            ApplicationReservation::AlreadyApplied => {
                return Ok(not_applied(
                    forward_id,
                    session.session_id.clone(),
                    context.session_generation,
                    TerminalProxyUnavailableReason::AlreadyApplied,
                ));
            }
            ApplicationReservation::TrackingCapacityReached => {
                return Ok(not_applied(
                    forward_id,
                    session.session_id.clone(),
                    context.session_generation,
                    TerminalProxyUnavailableReason::TrackingCapacityReached,
                ));
            }
        }
        let result = self
            .execute_script(
                target,
                forward_id,
                scripts.apply_script,
                ProxyAction::Apply,
                cancellation,
                policy_cancellation,
            )
            .await;
        match result {
            Ok(result) => {
                match result.outcome.clone() {
                    TerminalProxyApplyOutcome::Applied => self
                        .future_policy
                        .resolve_application(&key, ProxyApplicationResolution::ReadyToRestore),
                    TerminalProxyApplyOutcome::Unknown { .. }
                    | TerminalProxyApplyOutcome::Failed { .. }
                    | TerminalProxyApplyOutcome::Restored
                    | TerminalProxyApplyOutcome::PartiallyRestored => self
                        .future_policy
                        .resolve_application(&key, ProxyApplicationResolution::NeedsReconciliation),
                    TerminalProxyApplyOutcome::NotApplied { .. } => self
                        .future_policy
                        .resolve_application(&key, ProxyApplicationResolution::Remove),
                }
                Ok(result)
            }
            Err(error) => {
                // An unexpected adapter error can happen after input admission, so retain the
                // only recovery token and require a readback before another shell mutation.
                self.future_policy
                    .resolve_application(&key, ProxyApplicationResolution::NeedsReconciliation);
                Err(error)
            }
        }
    }

    /// The target still requires reverification through the single input gate. After cancellation, wait for the same execution receipt to avoid treating unknown entries as not applied. The history is only recorded once.
    ///
    /// @author kongweiguang
    async fn execute_script(
        &self,
        target: ProxyCommandTarget<'_>,
        forward_id: String,
        command: String,
        action: ProxyAction,
        cancellation: CancellationToken,
        policy_cancellation: Option<CancellationToken>,
    ) -> AppResult<TerminalProxyApplyResult> {
        let ProxyCommandTarget {
            session,
            context,
            binding,
        } = target;
        let command_id = uuid::Uuid::new_v4().to_string();
        let shell_request = ShellCommandRequest {
            session_id: session.session_id.clone(),
            expected_ui_binding: Some(binding),
            command_id: command_id.clone(),
            command: command.clone(),
            timeout: SHELL_COMMAND_TIMEOUT,
        };
        let shell_cancellation = CancellationToken::new();
        let execution = self
            .sessions
            .execute_shell_command(shell_request, shell_cancellation.clone());
        tokio::pin!(execution);
        let shell_result = if let Some(policy_cancellation) = policy_cancellation.as_ref() {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    shell_cancellation.cancel();
                    (&mut execution).await
                }
                _ = policy_cancellation.cancelled() => {
                    shell_cancellation.cancel();
                    (&mut execution).await
                }
                result = &mut execution => result,
            }
        } else {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    shell_cancellation.cancel();
                    (&mut execution).await
                }
                result = &mut execution => result,
            }
        };
        let outcome = match shell_result {
            Ok(outcome) => outcome,
            Err(error) => match error.public_code() {
                PublicErrorCode::CapabilityNotSupported | PublicErrorCode::Unsupported => {
                    return Ok(not_applied(
                        forward_id,
                        session.session_id.clone(),
                        context.session_generation,
                        TerminalProxyUnavailableReason::ShellIntegrationUnavailable,
                    ));
                }
                PublicErrorCode::Conflict => {
                    return Ok(not_applied(
                        forward_id,
                        session.session_id.clone(),
                        context.session_generation,
                        TerminalProxyUnavailableReason::PromptNotReady,
                    ));
                }
                PublicErrorCode::Cancelled => ShellCommandOutcome::Unknown {
                    command_id,
                    reason: ShellCommandUnknownReason::Cancelled,
                },
                PublicErrorCode::Timeout => ShellCommandOutcome::Unknown {
                    command_id,
                    reason: ShellCommandUnknownReason::TimedOut,
                },
                PublicErrorCode::OutcomeUnknown => ShellCommandOutcome::Unknown {
                    command_id,
                    reason: ShellCommandUnknownReason::MissingCompletion,
                },
                _ => return Err(error),
            },
        };
        let history = self
            .record_history(session, &command, context.shell_dialect)
            .await;
        let outcome = match outcome {
            ShellCommandOutcome::Finished { exit_code: 0, .. } => match action {
                ProxyAction::Apply => TerminalProxyApplyOutcome::Applied,
                ProxyAction::Restore => TerminalProxyApplyOutcome::Restored,
            },
            ShellCommandOutcome::Finished { exit_code, .. } => {
                TerminalProxyApplyOutcome::Failed { exit_code }
            }
            ShellCommandOutcome::Unknown { reason, .. } => {
                TerminalProxyApplyOutcome::Unknown { reason }
            }
        };
        let (history_recorded, history_skip_reason, history_error_code) = match history {
            Ok(history) => (Some(history.recorded), history.skip_reason, None),
            Err(error) => (None, None, Some(error.public_code())),
        };
        Ok(TerminalProxyApplyResult {
            forward_id,
            session_id: session.session_id.clone(),
            session_generation: context.session_generation,
            outcome,
            history_recorded,
            history_skip_reason,
            history_error_code,
        })
    }

    /// The script responsible for storing the source of the reused terminal history data and the masking rules is not modified. The original values from the shell environment are not recorded.
    async fn record_history(
        &self,
        session: &SessionInfo,
        command: &str,
        shell_dialect: RemoteShellDialect,
    ) -> AppResult<kerminal_domain::commands::CommandHistoryRecordResult> {
        let SessionTarget::Ssh(target) = &session.target else {
            return Err(AppError::conflict("代理命令历史目标已不再是 SSH"));
        };
        let (tab_id, pane_id) = match &session.owner {
            SessionOwner::Ui { tab_id, pane_id } => (Some(tab_id.clone()), Some(pane_id.clone())),
            _ => (None, None),
        };
        self.commands
            .record_history(CommandHistoryRecordRequest {
                command: command.to_owned(),
                source: CommandHistorySource::Tool,
                target: CommandHistoryTarget::Ssh,
                record: Some(true),
                session_id: Some(session.session_id.clone()),
                pane_id,
                tab_id,
                profile_id: None,
                remote_host_id: Some(target.host_id.clone()),
                cwd: target
                    .working_directory
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                shell: Some(dialect_name(shell_dialect)),
            })
            .await
    }
}

#[derive(Clone, Copy)]
enum ProxyAction {
    Apply,
    Restore,
}

/// Verify the session snapshot. If it is no longer valid in the target, do not choose another UI session as a replacement.
fn validate_session_target(
    session: &SessionInfo,
    binding: &UiSessionBinding,
    expected_host: Option<&HostId>,
) -> Option<TerminalProxyUnavailableReason> {
    if session.lifecycle != SessionLifecycle::Running {
        return Some(TerminalProxyUnavailableReason::SessionNotRunning);
    }
    if !matches!(binding.owner, SessionOwner::Ui { .. }) || session.owner != binding.owner {
        return Some(TerminalProxyUnavailableReason::SessionBindingMismatch);
    }
    let SessionTarget::Ssh(target) = &session.target else {
        return Some(TerminalProxyUnavailableReason::TargetNotSsh);
    };
    if expected_host.is_some_and(|expected| expected != &target.host_id) {
        return Some(TerminalProxyUnavailableReason::HostMismatch);
    }
    if target.command.is_some() {
        return Some(TerminalProxyUnavailableReason::InitialCommandPresent);
    }
    None
}

/// Before injection, verify the status of the trusted shell, empty input lines, and the status of the backup screen.
fn clean_prompt_reason(context: &TerminalCommandContext) -> Option<TerminalProxyUnavailableReason> {
    if context.alternate_screen {
        return Some(TerminalProxyUnavailableReason::AlternateScreen);
    }
    if context.shell_dialect == RemoteShellDialect::Unknown {
        return Some(TerminalProxyUnavailableReason::UnsupportedShellDialect);
    }
    if !matches!(context.availability, TerminalCommandAvailability::Available) {
        return Some(match context.availability {
            TerminalCommandAvailability::Available => return None,
            TerminalCommandAvailability::Unavailable(reason) => map_context_reason(reason),
        });
    }
    if !context.prompt_ready {
        return Some(TerminalProxyUnavailableReason::PromptNotReady);
    }
    if !context.prompt_line_empty {
        return Some(TerminalProxyUnavailableReason::PromptNotEmpty);
    }
    None
}

/// Map the reasons for terminal states to stable proxy interface results.
fn map_context_reason(reason: TerminalCommandUnavailableReason) -> TerminalProxyUnavailableReason {
    match reason {
        TerminalCommandUnavailableReason::NonUiOwner => {
            TerminalProxyUnavailableReason::SessionBindingMismatch
        }
        TerminalCommandUnavailableReason::SessionNotRunning => {
            TerminalProxyUnavailableReason::SessionNotRunning
        }
        TerminalCommandUnavailableReason::ShellIntegrationDisabled
        | TerminalCommandUnavailableReason::ShellIntegrationNotObserved => {
            TerminalProxyUnavailableReason::ShellIntegrationUnavailable
        }
        TerminalCommandUnavailableReason::AlternateScreen => {
            TerminalProxyUnavailableReason::AlternateScreen
        }
        TerminalCommandUnavailableReason::UnsupportedShellDialect => {
            TerminalProxyUnavailableReason::UnsupportedShellDialect
        }
        TerminalCommandUnavailableReason::ExternalInputObserved
        | TerminalCommandUnavailableReason::UiInputProjectionInvalidated
        | TerminalCommandUnavailableReason::InputWritePending
        | TerminalCommandUnavailableReason::ManagedCommandActive
        | TerminalCommandUnavailableReason::PromptNotReady => {
            TerminalProxyUnavailableReason::PromptNotReady
        }
    }
}

/// This is a basic condition for verifying SOCKS forwarding functionality. It should be used only in scripts generated for manual review, either on the local machine or remotely.
fn validate_reviewable_forward(
    snapshot: &PortForwardSnapshot,
    host_id: &HostId,
) -> Result<(), TerminalProxyUnavailableReason> {
    if snapshot.forward.config.host_id != *host_id {
        return Err(TerminalProxyUnavailableReason::HostMismatch);
    }
    if snapshot.forward.state != ForwardState::Active {
        return Err(TerminalProxyUnavailableReason::ForwardInactive);
    }
    proxy_script_execution_context(&snapshot.forward.config.kind)?;
    if snapshot.proxy_url.is_none() {
        return Err(TerminalProxyUnavailableReason::NoProxyEndpoint);
    }
    Ok(())
}

/// Only the local machine and the remote SOCKS proxy are designated as specific script execution locations.
fn proxy_script_execution_context(
    kind: &ForwardKind,
) -> Result<ProxyScriptExecutionContext, TerminalProxyUnavailableReason> {
    match kind {
        ForwardKind::Dynamic => Ok(ProxyScriptExecutionContext::LocalShell),
        ForwardKind::RemoteDynamic => Ok(ProxyScriptExecutionContext::RemoteShell),
        _ => Err(TerminalProxyUnavailableReason::WrongForwardKind),
    }
}

/// The remote interaction shell can only access the remote listener. The local Dynamic loopback endpoint is not the same network endpoint as the remote one.
fn validate_remote_forward(
    snapshot: &PortForwardSnapshot,
    host_id: &HostId,
) -> Result<(), TerminalProxyUnavailableReason> {
    validate_reviewable_forward(snapshot, host_id)?;
    if snapshot.forward.config.kind != ForwardKind::RemoteDynamic {
        return Err(TerminalProxyUnavailableReason::WrongForwardKind);
    }
    Ok(())
}

/// Verify the snapshot and return its SSH host ID, to prevent the caller from entering potentially conflicting host values.
fn validate_forward_result(
    snapshot: &PortForwardSnapshot,
) -> Result<HostId, TerminalProxyUnavailableReason> {
    validate_remote_forward(snapshot, &snapshot.forward.config.host_id)?;
    Ok(snapshot.forward.config.host_id.clone())
}

/// Converts an invalid follow-up policy target into a safe static application error.
fn forward_reason_error(reason: TerminalProxyUnavailableReason) -> AppError {
    match reason {
        TerminalProxyUnavailableReason::ForwardNotFound => {
            AppError::not_found("指定 SOCKS 转发不存在")
        }
        TerminalProxyUnavailableReason::ForwardInactive => {
            AppError::conflict("SOCKS 转发当前未运行")
        }
        TerminalProxyUnavailableReason::WrongForwardKind => AppError::capability_not_supported(
            "remote shell proxy requires a RemoteDynamic SOCKS forward",
        ),
        TerminalProxyUnavailableReason::NoProxyEndpoint => {
            AppError::capability_not_supported("SOCKS proxy endpoint")
        }
        TerminalProxyUnavailableReason::HostMismatch => {
            AppError::conflict("SOCKS 转发与目标主机不一致")
        }
        _ => AppError::conflict("SOCKS 转发不满足应用条件"),
    }
}

/// The results of the construction have not yet been injected into the command system, so no command history is generated.
fn not_applied(
    forward_id: String,
    session_id: SessionId,
    session_generation: u64,
    reason: TerminalProxyUnavailableReason,
) -> TerminalProxyApplyResult {
    TerminalProxyApplyResult {
        forward_id,
        session_id,
        session_generation,
        outcome: TerminalProxyApplyOutcome::NotApplied { reason },
        history_recorded: None,
        history_skip_reason: None,
        history_error_code: None,
    }
}

/// Only those prompt transient states that can be safely retried based on the typed results will be selected for consideration.
///
/// @author kongweiguang
fn retryable_prompt_reason(
    result: &TerminalProxyApplyResult,
) -> Option<TerminalProxyUnavailableReason> {
    match &result.outcome {
        TerminalProxyApplyOutcome::NotApplied { reason } if reason.is_safe_future_retry() => {
            Some(*reason)
        }
        _ => None,
    }
}

/// Map expired, consumed, or running retry authorizations into explicit conflicts to avoid implicit fallback to other panes.
///
/// @author kongweiguang
fn future_retry_claim_error(claim: FutureAttemptRetryClaim) -> AppError {
    match claim {
        FutureAttemptRetryClaim::PolicyChanged => {
            AppError::conflict("代理策略已变化，不能重试原会话意图")
        }
        FutureAttemptRetryClaim::AttemptMissing => AppError::conflict("原代理尝试已过期，不能重试"),
        FutureAttemptRetryClaim::InFlight => AppError::conflict("原代理尝试仍在执行"),
        FutureAttemptRetryClaim::NotRetryable => AppError::conflict("原代理结果不允许重试"),
        FutureAttemptRetryClaim::CapabilityChanged => {
            AppError::conflict("代理重试意图已使用或失效")
        }
    }
}

/// Other states of the read-back in shell are not equal to confirmation or cancellation. Instead, the unknown results of this write operation are retained uniformly.
fn outcome_as_apply_unknown(outcome: TerminalProxyReconcileOutcome) -> TerminalProxyApplyOutcome {
    let reason = match outcome {
        TerminalProxyReconcileOutcome::Unknown { reason } => reason,
        _ => ShellCommandUnknownReason::MissingCompletion,
    };
    TerminalProxyApplyOutcome::Unknown { reason }
}

/// Map supported dialects to historical metadata. Shell names are not determined from command output or user configurations.
fn dialect_name(dialect: RemoteShellDialect) -> String {
    match dialect {
        RemoteShellDialect::Posix => "posix-shell",
        RemoteShellDialect::Fish => "fish",
        RemoteShellDialect::PowerShell => "powershell",
        RemoteShellDialect::Unknown => "unknown",
    }
    .to_owned()
}

#[cfg(test)]
#[path = "../../tests/unit/terminal_proxy.rs"]
mod tests;

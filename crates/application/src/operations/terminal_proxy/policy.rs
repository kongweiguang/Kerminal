//! Manage explicitly enabled subsequent terminal policies and bounded session attempt states.
//!
//! @author kongweiguang

mod reconciliation;
pub(super) use self::reconciliation::ReconciliationReservation;

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
};

use kerminal_domain::identity::{HostId, SessionId};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{AppError, AppResult};

use super::{FutureProxyApplyRequest, FutureProxyApplyState, TerminalProxyUnavailableReason};

const MAX_FUTURE_ATTEMPTS: usize = 512;
const MAX_TRACKED_APPLICATIONS: usize = 256;

/// For the same session generation and policy version, automatic injection is allowed only once to avoid repeated ready notifications causing re-transmission.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct FutureAttemptKey {
    pub session_id: SessionId,
    pub session_generation: u64,
    pub policy_revision: u64,
    pub forward_id: String,
}

/// The information required for the recovery script during runtime is stored within the application itself. It is not written into configuration files, shell command parameters, or any historical records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct StoredProxyApplication {
    pub token: String,
    pub proxy_url: String,
    pub dialect: kerminal_domain::connections::RemoteShellDialect,
}

/// There can only be one proxy application per generation, to prevent multiple backups from overlapping each other in the recovery order.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct ProxyApplicationKey {
    pub session_id: SessionId,
    pub session_generation: u64,
    pub forward_id: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ApplicationStatus {
    Applying,
    ReadyToRestore,
    NeedsReconciliation,
    Reconciling,
    Restoring,
}

/// Completed shell operations are only considered completed when they have been confirmed to be in a valid state. Any unknown responses should not be treated as completed operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProxyApplicationResolution {
    ReadyToRestore,
    NeedsReconciliation,
    Remove,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FutureAttemptStatus {
    InFlight,
    RetryableNotApplied(TerminalProxyUnavailableReason),
    Finished,
}

#[derive(Clone)]
struct FutureAttempt {
    host_id: HostId,
    forward_id: String,
    cancellation: CancellationToken,
    status: FutureAttemptStatus,
    retry_capability: Option<Uuid>,
}

#[derive(Clone)]
struct TrackedApplication {
    value: StoredProxyApplication,
    status: ApplicationStatus,
}

#[derive(Default)]
struct FutureProxyPolicyData {
    policies: HashMap<HostId, FutureProxyApplyState>,
    attempts: HashMap<FutureAttemptKey, FutureAttempt>,
    attempt_order: VecDeque<FutureAttemptKey>,
    applications: HashMap<ProxyApplicationKey, TrackedApplication>,
    application_order: VecDeque<ProxyApplicationKey>,
}

/// The UI explicitly defines the bounded state of credentials shared during execution and injection. Cloning only shares the same data copy.
#[derive(Clone, Default)]
pub struct FutureProxyPolicyStore {
    inner: Arc<Mutex<FutureProxyPolicyData>>,
}

/// The result of automatic application attempts is categorized into three types: stale policies, duplicate events, and capacity protection-related issues.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FutureAttemptClaim {
    PolicyChanged,
    AlreadyProcessed,
    TrackingCapacityReached,
}

/// Explicit retries only accept one-time capabilities that were issued by the current attempt and have not yet been consumed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FutureAttemptRetryClaim {
    PolicyChanged,
    AttemptMissing,
    InFlight,
    NotRetryable,
    CapabilityChanged,
}

/// The application records the results of the mutual exclusion process. No scripts will be sent to the terminal until successful reservation is achieved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ApplicationReservation {
    Reserved,
    AlreadyApplied,
    TrackingCapacityReached,
}

impl FutureProxyPolicyStore {
    /// Create a policy table within the process. The configuration is not written down explicitly; the lifecycle of the policy is managed through clear UI operations and forward status management mechanisms.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancel the corresponding synchronization policy during forwarding, terminate ongoing attempts, and render the old retry capabilities ineffective due to changes in revisions.
    pub fn cancel_by_forward(&self, forward_id: &str) -> usize {
        let mut data = lock_recover(&self.inner);
        let mut affected = 0;
        for state in data.policies.values_mut() {
            if state.forward_id.as_deref() == Some(forward_id) {
                state.forward_id = None;
                state.revision = state.revision.saturating_add(1);
                affected += 1;
            }
        }
        for attempt in data.attempts.values_mut() {
            if attempt.forward_id == forward_id {
                if matches!(attempt.status, FutureAttemptStatus::InFlight) {
                    attempt.cancellation.cancel();
                    affected += 1;
                }
                attempt.status = FutureAttemptStatus::Finished;
                attempt.retry_capability = None;
            }
        }
        affected
    }

    /// Find the only valid original forwarding based on the entire session generation. Only the ID will be returned, and the credentials from memory will not be passed through the application layer.
    ///
    /// @author kongweiguang
    pub(super) fn unique_application_forward_id(
        &self,
        session_id: &SessionId,
        session_generation: u64,
    ) -> AppResult<Option<String>> {
        let data = lock_recover(&self.inner);
        let mut matching = data.applications.keys().filter(|key| {
            key.session_id == *session_id && key.session_generation == session_generation
        });
        let Some(key) = matching.next() else {
            return Ok(None);
        };
        if matching.next().is_some() {
            return Err(AppError::conflict(
                "当前终端存在多个代理恢复记录，无法安全选择原转发",
            ));
        }
        Ok(Some(key.forward_id.clone()))
    }

    /// When the application exits, the automatic policies are cleared and any ongoing attempts are canceled. The old retry capabilities become ineffective with each revision.
    pub fn cancel_all(&self) -> usize {
        let mut data = lock_recover(&self.inner);
        let mut affected = 0;
        for state in data.policies.values_mut() {
            if state.forward_id.take().is_some() {
                state.revision = state.revision.saturating_add(1);
                affected += 1;
            }
        }
        for attempt in data.attempts.values_mut() {
            if matches!(attempt.status, FutureAttemptStatus::InFlight) {
                attempt.cancellation.cancel();
                affected += 1;
            }
            attempt.status = FutureAttemptStatus::Finished;
            attempt.retry_capability = None;
        }
        affected
    }

    /// Return the snapshot of the independent host policy; if not set, the revision starts from zero and forward_id is empty.
    pub(super) fn state(&self, host_id: &HostId) -> FutureProxyApplyState {
        lock_recover(&self.inner)
            .policies
            .get(host_id)
            .cloned()
            .unwrap_or_else(|| FutureProxyApplyState {
                host_id: host_id.clone(),
                revision: 0,
                forward_id: None,
            })
    }

    /// Write the explicit policy using the revision CAS, and cancel any attempts that are currently running under the old policy; the completed state intent is rejected by the revision.
    pub(super) fn set(&self, request: FutureProxyApplyRequest) -> AppResult<FutureProxyApplyState> {
        let mut data = lock_recover(&self.inner);
        let current = data
            .policies
            .get(&request.host_id)
            .cloned()
            .unwrap_or_else(|| FutureProxyApplyState {
                host_id: request.host_id.clone(),
                revision: 0,
                forward_id: None,
            });
        if current.revision != request.expected_revision {
            return Err(AppError::conflict("后续代理策略已被其他操作更新"));
        }
        let revision = current
            .revision
            .checked_add(1)
            .ok_or_else(|| AppError::infrastructure("后续代理策略 revision 已耗尽"))?;
        for attempt in data.attempts.values_mut() {
            if attempt.host_id == request.host_id {
                if matches!(attempt.status, FutureAttemptStatus::InFlight) {
                    attempt.cancellation.cancel();
                }
                attempt.status = FutureAttemptStatus::Finished;
                attempt.retry_capability = None;
            }
        }
        let next = FutureProxyApplyState {
            host_id: request.host_id.clone(),
            revision,
            forward_id: request.forward_id,
        };
        data.policies.insert(request.host_id, next.clone());
        Ok(next)
    }

    /// When the policy revision still matches, a unique automatic attempt will be made. The token can be canceled when the forward process stops.
    ///
    /// @author kongweiguang
    pub(super) fn claim_attempt(
        &self,
        host_id: &HostId,
        forward_id: &str,
        key: FutureAttemptKey,
    ) -> Result<CancellationToken, FutureAttemptClaim> {
        let mut data = lock_recover(&self.inner);
        let matches_policy = data.policies.get(host_id).is_some_and(|state| {
            state.revision == key.policy_revision
                && state.forward_id.as_deref() == Some(forward_id)
                && key.forward_id == forward_id
        });
        if !matches_policy {
            return Err(FutureAttemptClaim::PolicyChanged);
        }
        if data.attempts.contains_key(&key) {
            return Err(FutureAttemptClaim::AlreadyProcessed);
        }
        if !reserve_attempt_slot(&mut data) {
            return Err(FutureAttemptClaim::TrackingCapacityReached);
        }
        let cancellation = CancellationToken::new();
        data.attempt_order.push_back(key.clone());
        data.attempts.insert(
            key,
            FutureAttempt {
                host_id: host_id.clone(),
                forward_id: forward_id.to_owned(),
                cancellation: cancellation.clone(),
                status: FutureAttemptStatus::InFlight,
                retry_capability: None,
            },
        );
        Ok(cancellation)
    }

    /// First, establish the final state. Then, only issue retry capabilities for the prompt transient results that are currently valid and not canceled, to avoid replaying unknown side effects.
    ///
    /// @author kongweiguang
    pub(super) fn finish_attempt(
        &self,
        host_id: &HostId,
        key: &FutureAttemptKey,
        retry_reason: Option<TerminalProxyUnavailableReason>,
        operation_cancelled: bool,
    ) -> Option<Uuid> {
        let mut data = lock_recover(&self.inner);
        let policy_matches = data.policies.get(host_id).is_some_and(|state| {
            state.revision == key.policy_revision
                && state.forward_id.as_deref() == Some(key.forward_id.as_str())
        });
        let attempt = data.attempts.get_mut(key)?;
        if attempt.host_id != *host_id
            || attempt.forward_id != key.forward_id
            || !matches!(attempt.status, FutureAttemptStatus::InFlight)
        {
            return None;
        }

        attempt.status = FutureAttemptStatus::Finished;
        attempt.retry_capability = None;
        if operation_cancelled || attempt.cancellation.is_cancelled() || !policy_matches {
            return None;
        }
        let reason = retry_reason.filter(|reason| reason.is_safe_future_retry())?;
        let capability = Uuid::new_v4();
        attempt.status = FutureAttemptStatus::RetryableNotApplied(reason);
        attempt.retry_capability = Some(capability);
        Some(capability)
    }

    /// It utilizes the retry capability that has not yet expired, ensuring that the unique attempt becomes ready for further processing.
    ///
    /// @author kongweiguang
    pub(super) fn begin_retry(
        &self,
        host_id: &HostId,
        key: &FutureAttemptKey,
        capability: Uuid,
    ) -> Result<CancellationToken, FutureAttemptRetryClaim> {
        let mut data = lock_recover(&self.inner);
        let policy_matches = data.policies.get(host_id).is_some_and(|state| {
            state.revision == key.policy_revision
                && state.forward_id.as_deref() == Some(key.forward_id.as_str())
        });
        if !policy_matches {
            return Err(FutureAttemptRetryClaim::PolicyChanged);
        }
        let attempt = data
            .attempts
            .get_mut(key)
            .ok_or(FutureAttemptRetryClaim::AttemptMissing)?;
        if attempt.host_id != *host_id || attempt.forward_id != key.forward_id {
            return Err(FutureAttemptRetryClaim::AttemptMissing);
        }
        match attempt.status {
            FutureAttemptStatus::InFlight => return Err(FutureAttemptRetryClaim::InFlight),
            FutureAttemptStatus::RetryableNotApplied(reason) if reason.is_safe_future_retry() => {}
            FutureAttemptStatus::RetryableNotApplied(_) | FutureAttemptStatus::Finished => {
                return Err(FutureAttemptRetryClaim::NotRetryable);
            }
        }
        if attempt.retry_capability != Some(capability) {
            return Err(FutureAttemptRetryClaim::CapabilityChanged);
        }
        let cancellation = CancellationToken::new();
        attempt.cancellation = cancellation.clone();
        attempt.status = FutureAttemptStatus::InFlight;
        attempt.retry_capability = None;
        Ok(cancellation)
    }

    /// While waiting for the prompt, we will simultaneously verify the policy version and attempt to obtain the token. This helps prevent any further injections after the forwarding process is interrupted.
    pub(super) fn policy_is_current(
        &self,
        host_id: &HostId,
        revision: u64,
        key: &FutureAttemptKey,
    ) -> bool {
        let data = lock_recover(&self.inner);
        let policy_matches = data.policies.get(host_id).is_some_and(|state| {
            state.revision == revision
                && state.forward_id.as_deref() == Some(key.forward_id.as_str())
        });
        let attempt_is_active = data.attempts.get(key).is_some_and(|attempt| {
            attempt.host_id == *host_id
                && attempt.forward_id == key.forward_id
                && matches!(attempt.status, FutureAttemptStatus::InFlight)
                && !attempt.cancellation.is_cancelled()
        });
        policy_matches && attempt_is_active
    }

    /// It can only be injected after the state is restored. When it is fully loaded, it will fail close without discarding the recovery credentials of other active sessions.
    pub(super) fn reserve_application(
        &self,
        key: ProxyApplicationKey,
        value: StoredProxyApplication,
    ) -> ApplicationReservation {
        let mut data = lock_recover(&self.inner);
        let same_session = data.applications.keys().any(|existing| {
            existing.session_id == key.session_id
                && existing.session_generation == key.session_generation
        });
        if same_session {
            return ApplicationReservation::AlreadyApplied;
        }
        remove_other_generations(&mut data, &key.session_id, key.session_generation);
        if data.applications.len() >= MAX_TRACKED_APPLICATIONS {
            return ApplicationReservation::TrackingCapacityReached;
        }
        data.application_order.push_back(key.clone());
        data.applications.insert(
            key,
            TrackedApplication {
                value,
                status: ApplicationStatus::Applying,
            },
        );
        ApplicationReservation::Reserved
    }

    /// Extract the recovered credentials and set the mutual exclusion flag. Repeated clicks will not cause both undo scripts to execute simultaneously.
    pub(super) fn begin_restore(
        &self,
        key: &ProxyApplicationKey,
    ) -> Option<StoredProxyApplication> {
        let mut data = lock_recover(&self.inner);
        let application = data.applications.get_mut(key)?;
        if application.status != ApplicationStatus::ReadyToRestore {
            return None;
        }
        application.status = ApplicationStatus::Restoring;
        Some(application.value.clone())
    }

    /// Update the atomic state based on the results obtained from this write or read-back operation, without leaving any intermediate states that can be concurrently accessed.
    pub(super) fn resolve_application(
        &self,
        key: &ProxyApplicationKey,
        resolution: ProxyApplicationResolution,
    ) {
        let mut data = lock_recover(&self.inner);
        match resolution {
            ProxyApplicationResolution::Remove => {
                data.applications.remove(key);
                data.application_order.retain(|existing| existing != key);
            }
            ProxyApplicationResolution::ReadyToRestore => {
                if let Some(application) = data.applications.get_mut(key) {
                    application.status = ApplicationStatus::ReadyToRestore;
                }
            }
            ProxyApplicationResolution::NeedsReconciliation => {
                if let Some(application) = data.applications.get_mut(key) {
                    application.status = ApplicationStatus::NeedsReconciliation;
                }
            }
        }
    }
}

/// Clean up the script credentials of the old generation; reconnecting the shell will no longer share the old process environment.
fn remove_other_generations(
    data: &mut FutureProxyPolicyData,
    session_id: &SessionId,
    current_generation: u64,
) {
    let obsolete: Vec<_> = data
        .applications
        .keys()
        .filter(|key| key.session_id == *session_id && key.session_generation != current_generation)
        .cloned()
        .collect();
    for key in obsolete {
        data.applications.remove(&key);
        data.application_order.retain(|existing| existing != &key);
    }
}

/// Only those old attempts that have already been completed will be eliminated. If all slots are currently in use, then new requests will be rejected to maintain a clear boundary between different versions.
fn reserve_attempt_slot(data: &mut FutureProxyPolicyData) -> bool {
    while data.attempts.len() >= MAX_FUTURE_ATTEMPTS {
        let completed_index = data.attempt_order.iter().position(|key| {
            data.attempts
                .get(key)
                .is_none_or(|attempt| !matches!(attempt.status, FutureAttemptStatus::InFlight))
        });
        let Some(index) = completed_index else {
            return false;
        };
        if let Some(key) = data.attempt_order.remove(index) {
            data.attempts.remove(&key);
        }
    }
    true
}

/// When lock poisoning occurs, it’s necessary to retain any already committed policies/retrieved credentials, afin to prevent the resource cleanup process from failing.
fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

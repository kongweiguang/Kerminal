//! A stateless qualification and backoff strategy for automatic reconnection of terminals; SessionManager is responsible for maintaining the unique running state and canceling tasks.
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use kerminal_application::AppError;
use kerminal_domain::{
    identity::HostId,
    sessions::{SessionExitStatus, SessionOwner, SessionTarget},
};
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

// Network disconnections often occur due to switching between docking stations/monitors or VPN jitter. The backoff budget covers about two minutes, and the issue can still be resolved within a limited number of attempts.
const MAX_ATTEMPTS: u8 = 8;
const INITIAL_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(30);
/// The minimum interval between two automatic reconnection attempts on the same host, to prevent multiple tabs/spill pane requests from overwhelming the anti-burst traffic limit.
const HOST_RECONNECT_MIN_GAP: Duration = Duration::from_secs(2);
/// The initial sharing cooldown and upper limit (3s → 6s → 12s → 24s → 30s) during the failed reconnection attempt will be applied automatically when the host reconnects.
const HOST_FAILURE_INITIAL_COOLDOWN: Duration = Duration::from_secs(3);
const HOST_FAILURE_MAX_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_TRACKED_HOST_RECONNECTS: usize = 64;

/// A pure strategy that the manager can re-evaluate each time a connection is lost; attempts to count tasks whose lifecycle is still held by a single session owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AutoReconnectPolicy {
    max_attempts: u8,
    initial_delay: Duration,
    maximum_delay: Duration,
}

impl Default for AutoReconnectPolicy {
    /// Limit the total number of retries and the maximum exponential backoff value, to avoid persistent connection storms caused by temporary disconnections.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self {
            max_attempts: MAX_ATTEMPTS,
            initial_delay: INITIAL_DELAY,
            maximum_delay: MAX_DELAY,
        }
    }
}

/// Input for a single disconnect; generation is incremented by the existing SessionManager incarnation rather than a separate policy state.
///
/// @author kongweiguang
pub(crate) struct AutoReconnectContext<'a> {
    pub owner: &'a SessionOwner,
    pub target: &'a SessionTarget,
    pub failure: &'a AppError,
    pub manually_closed: bool,
    pub exit_status: Option<&'a SessionExitStatus>,
    pub attempts_started: u8,
    pub session_generation: u64,
}

/// The reasons for rejecting reconnection can be used for internal diagnosis and policy testing, and are not mapped to new error codes that are user-facing.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AutoReconnectSuppression {
    Disabled,
    Cancelled,
    GenerationChanged,
    NotUiOwned,
    NotSsh,
    InitialCommand,
    ManualClose,
    HasExitStatus,
    NotRetryableDisconnect,
    AttemptsExhausted,
}

/// The immutable plan handed to the Manager-owned sleeper; an expired generation must not start a new transport.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AutoReconnectPlan {
    pub attempt: u8,
    pub delay: Duration,
    pub session_generation: u64,
}

/// When the qualification is successful, the next bounded attempt will be provided. The strategy itself does not create any tasks or a “second session registry”.
///
/// @author kongweiguang
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AutoReconnectDecision {
    Retry(AutoReconnectPlan),
    Suppressed(AutoReconnectSuppression),
}

impl AutoReconnectPolicy {
    /// Only the interactive SSH sessions owned by the UI can be placed back into the retry queue due to typed disconnect.
    ///
    /// The setting switch should be set to the current `TerminalSettings.auto_reconnect`; before
    /// each retry, it is necessary to call `validate_plan`. Otherwise, changes to the off-setting
    /// or session generation will cause the queued plans to become invalid.
    ///
    /// @author kongweiguang
    pub(crate) fn decide(
        self,
        setting_enabled: bool,
        context: AutoReconnectContext<'_>,
    ) -> AutoReconnectDecision {
        if !setting_enabled {
            return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::Disabled);
        }
        if !matches!(context.owner, SessionOwner::Ui { .. }) {
            return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::NotUiOwned);
        }
        match context.target {
            SessionTarget::Ssh(target) if target.command.is_none() => {}
            SessionTarget::Ssh(_) => {
                return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::InitialCommand);
            }
            _ => {
                return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::NotSsh);
            }
        }
        if context.manually_closed {
            return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::ManualClose);
        }
        if context.exit_status.is_some() {
            return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::HasExitStatus);
        }
        // After entering the retry loop, if the cleanup of the old transport times out or the
        // reconnection fails (such as a connection being refused after sshd restarts), it still
        // points to the same disconnection. In this case, retrying can continue. However, the
        // first-time failed timeouts and connection errors do not trigger automatic reconnection.
        // Authentication, host key, and conflict errors will not be processed in this branch.
        let transport_failure_inside_retry_cycle = context.attempts_started > 0
            && matches!(
                context.failure.public_code(),
                kerminal_application::PublicErrorCode::Timeout
                    | kerminal_application::PublicErrorCode::Infrastructure
            );
        if !context.failure.is_retryable_remote_disconnect()
            && !transport_failure_inside_retry_cycle
        {
            return AutoReconnectDecision::Suppressed(
                AutoReconnectSuppression::NotRetryableDisconnect,
            );
        }
        if context.attempts_started >= self.max_attempts {
            return AutoReconnectDecision::Suppressed(AutoReconnectSuppression::AttemptsExhausted);
        }

        let attempt = context.attempts_started + 1;
        AutoReconnectDecision::Retry(AutoReconnectPlan {
            attempt,
            delay: self.delay_for_attempt(attempt),
            session_generation: context.session_generation,
        })
    }

    /// After waking up from the sleep mode, review the real-time settings and cancel the generation process to prevent old targets from resuming after being manually disabled.
    ///
    /// @author kongweiguang
    pub(crate) fn validate_plan(
        self,
        plan: AutoReconnectPlan,
        setting_enabled: bool,
        cancelled: bool,
        current_generation: u64,
    ) -> Result<(), AutoReconnectSuppression> {
        if !setting_enabled {
            return Err(AutoReconnectSuppression::Disabled);
        }
        if cancelled {
            return Err(AutoReconnectSuppression::Cancelled);
        }
        if plan.session_generation != current_generation {
            return Err(AutoReconnectSuppression::GenerationChanged);
        }
        Ok(())
    }

    /// Returns the maximum number of automatic reconnections allowed by the current policy, for display of progress during runtime projection.
    ///
    /// @author kongweiguang
    pub(crate) fn max_attempts(self) -> u8 {
        self.max_attempts
    }

    /// The number of attempts increases exponentially, with a maximum limit. This ensures that even in cases of continuous disconnection, there is still a chance for recovery, along with a limited number of retries.
    ///
    /// @author kongweiguang
    fn delay_for_attempt(self, attempt: u8) -> Duration {
        let mut delay = self.initial_delay;
        for _ in 1..attempt {
            delay = delay.saturating_mul(2).min(self.maximum_delay);
        }
        delay
    }
}

/// A single host can automatically reconnect to the gate and cooling system when sessions are disconnected. This ensures that multiple sessions on the same host can be reconnected in a serial manner, avoiding peak times for recovery.
///
/// @author kongweiguang
struct HostReconnectSlot {
    gate: Arc<AsyncMutex<()>>,
    wake: Arc<Notify>,
    consecutive_failures: u32,
    next_allowed_at: Option<Instant>,
    last_touched: Instant,
}

/// Guards who hold serial locks that automatically reconnect to the same host must be registered as successful or failed before they can be released, or they must be safely released by Drop.
///
/// @author kongweiguang
pub(crate) struct HostReconnectPermit {
    _guard: OwnedMutexGuard<()>,
}

/// Reconnect multiple sessions based on HostId to avoid blocking the server when multiple tabs or split panes disconnect simultaneously within a short period of time.
///
/// The manual reconnection does not go through this gate, but the failure cooldown of the corresponding host will be cleared upon success.
///
/// @author kongweiguang
#[derive(Clone)]
pub(crate) struct HostReconnectCoordinator {
    slots: Arc<StdMutex<HashMap<HostId, HostReconnectSlot>>>,
    min_gap: Duration,
    initial_failure_cooldown: Duration,
    max_failure_cooldown: Duration,
}

impl Default for HostReconnectCoordinator {
    /// Uses the default interval of 2 seconds for staggering access to the same host, along with a shared cooling mechanism for failures occurring within the range of 3 seconds to 30 seconds.
    ///
    /// @author kongweiguang
    fn default() -> Self {
        Self::new(
            HOST_RECONNECT_MIN_GAP,
            HOST_FAILURE_INITIAL_COOLDOWN,
            HOST_FAILURE_MAX_COOLDOWN,
        )
    }
}

impl HostReconnectCoordinator {
    /// This component is responsible for coordinating the adjustment of peak/cooling parameters during product development and unit testing processes.
    ///
    /// @author kongweiguang
    pub(crate) fn new(
        min_gap: Duration,
        initial_failure_cooldown: Duration,
        max_failure_cooldown: Duration,
    ) -> Self {
        Self {
            slots: Arc::new(StdMutex::new(HashMap::new())),
            min_gap,
            initial_failure_cooldown,
            max_failure_cooldown,
        }
    }

    /// Obtain the permission for automatic reconnection of serial connections to the same host, and
    /// wait for the host-level cooling window for error-free operation/failure to expire. When the
    /// cancel or manual reconnection is successful, it will immediately wake up the system,
    /// preventing any session on the same host from being trapped in the old cooling state.
    ///
    /// @author kongweiguang
    pub(crate) async fn acquire(
        &self,
        host_id: &HostId,
        cancellation: &CancellationToken,
    ) -> Option<HostReconnectPermit> {
        let (gate, wake) = self.host_gate(host_id);
        let guard = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return None,
            guard = gate.lock_owned() => guard,
        };
        loop {
            let notified = wake.notified();
            let wait_until = self.next_allowed_at(host_id);
            let Some(deadline) = wait_until else {
                break;
            };
            let now = Instant::now();
            if deadline <= now {
                break;
            }
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return None,
                _ = notified => continue,
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
        if cancellation.is_cancelled() {
            return None;
        }
        Some(HostReconnectPermit { _guard: guard })
    }

    /// Success in reconnecting automatically once: The cooldown period is reset, and a short interval between peaks is maintained to allow other sessions on the same host to resume in an orderly manner.
    ///
    /// @author kongweiguang
    pub(crate) fn record_auto_success(&self, host_id: &HostId) {
        let now = Instant::now();
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = slots.get_mut(host_id) {
            slot.consecutive_failures = 0;
            slot.next_allowed_at = (!self.min_gap.is_zero()).then_some(now + self.min_gap);
            slot.last_touched = now;
        }
    }

    /// Reconnect after a timeout or authentication failure: Proceed with the host’s shared cooling window to prevent other sessions on the same host from continuing to fail.
    ///
    /// @author kongweiguang
    pub(crate) fn record_auto_failure(&self, host_id: &HostId) {
        let now = Instant::now();
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = slots
            .entry(host_id.clone())
            .or_insert_with(|| HostReconnectSlot {
                gate: Arc::new(AsyncMutex::new(())),
                wake: Arc::new(Notify::new()),
                consecutive_failures: 0,
                next_allowed_at: None,
                last_touched: now,
            });
        slot.consecutive_failures = slot.consecutive_failures.saturating_add(1);
        let shift = slot.consecutive_failures.saturating_sub(1).min(4);
        let cooldown = self
            .initial_failure_cooldown
            .saturating_mul(1_u32 << shift)
            .min(self.max_failure_cooldown)
            .max(self.min_gap);
        slot.next_allowed_at = Some(now + cooldown);
        slot.last_touched = now;
    }

    /// The old host’s cooling state will be immediately terminated when a manual reconnection is successful, and tasks that were waiting for the old cooling state will be awakened.
    ///
    /// @author kongweiguang
    pub(crate) fn clear_cooldown(&self, host_id: &HostId) {
        let now = Instant::now();
        let wake = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.get_mut(host_id).map(|slot| {
                slot.consecutive_failures = 0;
                slot.next_allowed_at = None;
                slot.last_touched = now;
                Arc::clone(&slot.wake)
            })
        };
        if let Some(wake) = wake {
            wake.notify_waiters();
        }
    }

    /// Read the serial gate and wake-up device information of the current host. When the capacity exceeds the limit, eliminate the oldest idle slots to prevent the table from growing indefinitely.
    ///
    /// @author kongweiguang
    fn host_gate(&self, host_id: &HostId) -> (Arc<AsyncMutex<()>>, Arc<Notify>) {
        let now = Instant::now();
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = slots.get_mut(host_id) {
            slot.last_touched = now;
            return (Arc::clone(&slot.gate), Arc::clone(&slot.wake));
        }
        while slots.len() >= MAX_TRACKED_HOST_RECONNECTS {
            let victim = slots
                .iter()
                .filter(|(_, slot)| {
                    Arc::strong_count(&slot.gate) == 1
                        && slot.next_allowed_at.is_none_or(|deadline| deadline <= now)
                })
                .min_by_key(|(_, slot)| slot.last_touched)
                .map(|(id, _)| id.clone());
            let Some(victim) = victim else {
                break;
            };
            slots.remove(&victim);
        }
        let gate = Arc::new(AsyncMutex::new(()));
        let wake = Arc::new(Notify::new());
        slots.insert(
            host_id.clone(),
            HostReconnectSlot {
                gate: Arc::clone(&gate),
                wake: Arc::clone(&wake),
                consecutive_failures: 0,
                next_allowed_at: None,
                last_touched: now,
            },
        );
        (gate, wake)
    }

    /// Returns the current sharing cooldown period for the target host. No locks are held, and no asynchronous waits occur during the process.
    ///
    /// @author kongweiguang
    fn next_allowed_at(&self, host_id: &HostId) -> Option<Instant> {
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots.get(host_id).and_then(|slot| slot.next_allowed_at)
    }
}

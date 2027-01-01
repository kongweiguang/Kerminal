//! Project real transfer terminal states and natural Agent exits as system notifications, retaining a retryable shutdown owner.
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use kerminal_application::{
    AppError, AppResult, PublicErrorCode,
    agents::{AgentService, AgentSessionView},
    connections::management::HostManagementService,
    platform::{DesktopNotificationEvent, DesktopNotificationService, WindowVisibility},
    sessions::{SessionFilter, SessionService, TerminalHostSignal},
    transfers::{TransferQueueSubscription, TransferService},
};
use kerminal_domain::{
    agents::AgentSessionStatus,
    files::{FileEndpoint, TransferStatus, TransferSummary},
    identity::{AgentSessionId, HostId, SessionId, TransferId},
    sessions::{SessionInfo, SessionLifecycle, SessionOwner},
};
use tokio::{
    runtime::Handle,
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, interval, timeout_at},
};
use tokio_util::sync::CancellationToken;

const AGENT_SESSION_SCAN_INTERVAL: Duration = Duration::from_millis(500);
const MAX_NOTIFICATION_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Sole transfer listener; on timeout keep the join handle to retry closing with a new absolute deadline.
pub(crate) struct NotificationBridge {
    cancellation: CancellationToken,
    worker: Option<JoinHandle<()>>,
}

impl NotificationBridge {
    /// Subscribe to transfer and terminal signals before reading the initial snapshot so new events during startup are not missed.
    ///
    /// @author kongweiguang
    pub(crate) async fn start(
        runtime: Handle,
        transfers: TransferService,
        hosts: HostManagementService,
        sessions: Arc<dyn SessionService>,
        agents: Arc<dyn AgentService>,
        notifications: Arc<DesktopNotificationService>,
    ) -> Self {
        let subscription = transfers.subscribe();
        let host_signals = sessions.subscribe_host_signals();
        let initial_agent_sessions = match sessions.list(SessionFilter::default()).await {
            Ok(sessions) => Some(sessions),
            Err(error) => {
                tracing::warn!(
                    event = "INITIAL_AGENT_NOTIFICATION_SNAPSHOT_FAILED",
                    code = error.public_code().as_str()
                );
                None
            }
        };
        let cancellation = CancellationToken::new();
        let worker_cancellation = cancellation.clone();
        let worker = runtime.spawn(run_notification_bridge(
            NotificationBridgeServices {
                transfers,
                hosts,
                sessions,
                agents,
                notifications,
            },
            subscription,
            host_signals,
            initial_agent_sessions,
            worker_cancellation,
        ));
        Self {
            cancellation,
            worker: Some(worker),
        }
    }

    /// Stop waiting for new transfer wakeups; the worker exits normally after the current system notification is sent.
    pub(crate) fn begin_shutdown(&self) {
        self.cancellation.cancel();
    }

    /// Join the same worker within the caller's absolute deadline; on timeout do not drop the unfinished owner.
    pub(crate) async fn shutdown_until(&mut self, deadline: Instant) -> AppResult<()> {
        self.begin_shutdown();
        let Some(worker) = self.worker.as_mut() else {
            return Ok(());
        };
        match timeout_at(deadline, worker).await {
            Ok(Ok(())) => {
                self.worker.take();
                Ok(())
            }
            Ok(Err(error)) => {
                self.worker.take();
                Err(AppError::infrastructure_with_source(
                    "系统通知事件桥接任务异常终止",
                    error,
                ))
            }
            Err(_) => Err(AppError::timeout("等待系统通知事件桥接关闭")),
        }
    }
}

/// Put the services needed by the notification bridge into a private context to avoid exposing too many independent dependencies in the worker signature.
/// @author kongweiguang
struct NotificationBridgeServices {
    transfers: TransferService,
    hosts: HostManagementService,
    sessions: Arc<dyn SessionService>,
    agents: Arc<dyn AgentService>,
    notifications: Arc<DesktopNotificationService>,
}

/// Consume bounded terminal signals and rebuild terminal states from the authoritative transfer snapshot; cancel and shutdown share the same worker.
///
/// @author kongweiguang
async fn run_notification_bridge(
    services: NotificationBridgeServices,
    mut subscription: TransferQueueSubscription,
    mut host_signals: tokio::sync::broadcast::Receiver<TerminalHostSignal>,
    initial_agent_sessions: Option<Vec<SessionInfo>>,
    cancellation: CancellationToken,
) {
    let NotificationBridgeServices {
        transfers,
        hosts,
        sessions,
        agents,
        notifications,
    } = services;
    let mut active_since = HashMap::<TransferId, Instant>::new();
    let mut handled = HashSet::<TransferId>::new();
    let mut agent_tracker = AgentNotificationTracker::default();
    if let Some(initial_agent_sessions) = initial_agent_sessions {
        agent_tracker.establish_baseline(&initial_agent_sessions, Instant::now());
    }
    let initial = transfers.list().await;
    let now = Instant::now();
    for summary in &initial {
        if is_terminal(summary.status) {
            handled.insert(summary.id.clone());
        } else {
            active_since.insert(summary.id.clone(), now);
        }
    }

    let mut agent_scan = interval(AGENT_SESSION_SCAN_INTERVAL);
    agent_scan.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // interval fires its first tick immediately; consume it then scan at a fixed period, with the startup snapshot already as the historical baseline.
    agent_scan.tick().await;
    let mut transfer_subscription_open = true;
    let mut host_subscription_open = true;
    loop {
        // Each round checks for shutdown first; normal events use fair selection so continuous transfer wakeups cannot starve terminal host signals.
        if cancellation.is_cancelled() {
            return;
        }
        tokio::select! {
            _ = cancellation.cancelled() => return,
            _ = agent_scan.tick() => {
                let snapshot = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return,
                    result = sessions.list(SessionFilter::default()) => match result {
                        Ok(snapshot) => snapshot,
                        Err(error) => {
                            tracing::warn!(
                                event = "AGENT_NOTIFICATION_SESSION_SCAN_FAILED",
                                code = error.public_code().as_str()
                            );
                            continue;
                        }
                    },
                };
                deliver_agent_notifications(
                    &sessions,
                    &agents,
                    &notifications,
                    &mut agent_tracker,
                    snapshot,
                    &cancellation,
                ).await;
            }
            wake = subscription.recv(cancellation.child_token()), if transfer_subscription_open => {
                if wake.is_none() {
                    transfer_subscription_open = false;
                    continue;
                }
                deliver_transfer_notifications(
                    &transfers,
                    &hosts,
                    &notifications,
                    &mut active_since,
                    &mut handled,
                    &cancellation,
                ).await;
            }
            signal = host_signals.recv(), if host_subscription_open => {
                match signal {
                    Ok(signal) => {
                        if matches!(&signal, TerminalHostSignal::ClipboardWrite { .. }) {
                            continue;
                        }
                        let (session_id, _) = signal.session_identity();
                        let current = tokio::select! {
                            biased;
                            _ = cancellation.cancelled() => return,
                            result = sessions.terminal_command_context(session_id.clone()) => result,
                        };
                        match current {
                            Ok(context) if signal.matches_session_context(&context) => {
                                deliver_terminal_notification(&notifications, signal, &cancellation).await;
                            }
                            Ok(_) => {}
                            Err(error) => tracing::warn!(
                                event = "TERMINAL_NOTIFICATION_GENERATION_UNAVAILABLE",
                                code = error.public_code().as_str()
                            ),
                        }
                    },
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                        tracing::warn!(event = "TERMINAL_HOST_SIGNALS_LAGGED", skipped = count);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => host_subscription_open = false,
                }
            }
        }
    }
}

/// Project terminal requests into existing notification service events; clipboard signals are left to UI consumers that respect settings.
///
/// @author kongweiguang
async fn deliver_terminal_notification(
    notifications: &DesktopNotificationService,
    signal: TerminalHostSignal,
    cancellation: &CancellationToken,
) {
    let event = match signal {
        TerminalHostSignal::DesktopNotification {
            session_id,
            title,
            body,
            ..
        } => DesktopNotificationEvent::TerminalNotification {
            session_id,
            title,
            body,
        },
        TerminalHostSignal::CommandCompleted {
            session_id,
            exit_code,
            duration_ms,
            ..
        } => DesktopNotificationEvent::TerminalCommandCompleted {
            session_id,
            exit_code,
            duration_ms,
        },
        TerminalHostSignal::Bell { session_id, .. } => {
            DesktopNotificationEvent::TerminalBell { session_id }
        }
        TerminalHostSignal::ClipboardWrite { .. } => return,
    };
    let visibility = match notifications.window_visibility() {
        Ok(visibility) => visibility,
        Err(error) => {
            tracing::warn!(
                event = "WINDOW_VISIBILITY_UNAVAILABLE",
                code = error.public_code().as_str()
            );
            return;
        }
    };
    if cancellation.is_cancelled() {
        return;
    }
    if let Err(error) = notifications.notify(event, visibility).await {
        tracing::warn!(
            event = "TERMINAL_NOTIFICATION_FAILED",
            code = error.public_code().as_str()
        );
    }
}

/// Exclude old exit records with the startup snapshot and schedule notifications only for Agent natural exits observed during the run.
#[derive(Default)]
struct AgentNotificationTracker {
    observations: HashMap<SessionId, AgentObservation>,
    delivered: HashSet<AgentCompletionIdentity>,
    initialized: bool,
}

/// Identity of one Agent CLI run; stable SessionId combined with Agent owner for deduplication.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct AgentCompletionIdentity {
    agent_session_id: AgentSessionId,
    session_id: SessionId,
}

/// Store start time, retry backoff, and completion flag without modifying the Agent's own lifecycle state.
struct AgentObservation {
    identity: AgentCompletionIdentity,
    started_at: Option<Instant>,
    retry_after: Instant,
    retry_count: u8,
    suppressed: bool,
}

/// A single real Exited state and its observed runtime duration.
struct AgentCompletionCandidate {
    identity: AgentCompletionIdentity,
    duration: Duration,
}

impl AgentNotificationTracker {
    /// Mark sessions already exited before composition startup as historical and never send old notifications at startup.
    ///
    /// @author kongweiguang
    fn establish_baseline(&mut self, sessions: &[SessionInfo], now: Instant) {
        self.initialized = true;
        for session in sessions {
            let Some(agent_session_id) = agent_owner_id(session) else {
                continue;
            };
            let identity = AgentCompletionIdentity {
                agent_session_id: agent_session_id.clone(),
                session_id: session.session_id.clone(),
            };
            let suppressed = session.lifecycle == SessionLifecycle::Exited
                || matches!(
                    session.lifecycle,
                    SessionLifecycle::Closing | SessionLifecycle::Closed | SessionLifecycle::Failed
                );
            if suppressed {
                self.delivered.insert(identity.clone());
            }
            self.observations.insert(
                session.session_id.clone(),
                AgentObservation {
                    identity,
                    started_at: (session.lifecycle == SessionLifecycle::Running).then_some(now),
                    retry_after: now,
                    retry_count: 0,
                    suppressed,
                },
            );
        }
    }

    /// Record the current session snapshot; historical snapshots only build the baseline, and only runtime Exited produces one candidate.
    ///
    /// @author kongweiguang
    fn observe_snapshot(
        &mut self,
        sessions: &[SessionInfo],
        now: Instant,
    ) -> Vec<AgentCompletionCandidate> {
        let baseline = !self.initialized;
        self.initialized = true;
        let present = sessions
            .iter()
            .filter(|session| agent_owner_id(session).is_some())
            .count();
        let mut current_ids = HashSet::with_capacity(present);
        let mut candidates = Vec::new();

        for session in sessions {
            let Some(agent_session_id) = agent_owner_id(session) else {
                continue;
            };
            let session_id = session.session_id.clone();
            current_ids.insert(session_id.clone());
            let identity = AgentCompletionIdentity {
                agent_session_id: agent_session_id.clone(),
                session_id: session_id.clone(),
            };
            let observation = self
                .observations
                .entry(session_id.clone())
                .or_insert_with(|| AgentObservation {
                    identity: identity.clone(),
                    started_at: (session.lifecycle == SessionLifecycle::Running).then_some(now),
                    retry_after: now,
                    retry_count: 0,
                    suppressed: false,
                });
            if observation.identity != identity {
                self.delivered.remove(&observation.identity);
                *observation = AgentObservation {
                    identity: identity.clone(),
                    started_at: (session.lifecycle == SessionLifecycle::Running).then_some(now),
                    retry_after: now,
                    retry_count: 0,
                    suppressed: false,
                };
            }

            match session.lifecycle {
                SessionLifecycle::Starting => {}
                SessionLifecycle::Running => {
                    observation.started_at.get_or_insert(now);
                }
                SessionLifecycle::Exited if baseline => {
                    observation.suppressed = true;
                    self.delivered.insert(identity);
                }
                SessionLifecycle::Exited if session.exit_status.is_none() => {
                    observation.suppressed = true;
                    self.delivered.insert(identity);
                }
                SessionLifecycle::Exited
                    if !observation.suppressed
                        && !self.delivered.contains(&identity)
                        && now >= observation.retry_after =>
                {
                    candidates.push(AgentCompletionCandidate {
                        identity,
                        duration: observation
                            .started_at
                            .map(|started| now.saturating_duration_since(started))
                            .unwrap_or(Duration::ZERO),
                    });
                }
                SessionLifecycle::Exited => {}
                SessionLifecycle::Closing | SessionLifecycle::Closed | SessionLifecycle::Failed => {
                    observation.suppressed = true;
                    self.delivered.insert(identity);
                }
            }
        }

        self.observations
            .retain(|session_id, _| current_ids.contains(session_id));
        let live_identities = self
            .observations
            .values()
            .map(|observation| observation.identity.clone())
            .collect::<HashSet<_>>();
        self.delivered
            .retain(|identity| live_identities.contains(identity));
        candidates
    }

    /// Schedule bounded retries only when a notification API returns an error, avoiding a 500ms retry storm from OS notification failures.
    ///
    /// @author kongweiguang
    fn back_off_after_failure(&mut self, identity: &AgentCompletionIdentity, now: Instant) {
        let Some(observation) = self.observations.get_mut(&identity.session_id) else {
            return;
        };
        if observation.identity != *identity {
            return;
        }
        observation.retry_count = observation.retry_count.saturating_add(1).min(6);
        let delay_seconds = 1_u64 << observation.retry_count.saturating_sub(1);
        observation.retry_after =
            now + Duration::from_secs(delay_seconds).min(MAX_NOTIFICATION_RETRY_DELAY);
    }

    /// Notifications already committed or suppressed by policy are not resent; only system send errors keep retrying the same candidate.
    ///
    /// @author kongweiguang
    fn mark_processed(&mut self, identity: &AgentCompletionIdentity) {
        if let Some(observation) = self.observations.get_mut(&identity.session_id)
            && observation.identity == *identity
        {
            observation.suppressed = true;
            self.delivered.insert(identity.clone());
        }
    }
}

/// Read Agent identity from the runtime owner, ignoring UI, MCP, and other background sessions.
///
/// @author kongweiguang
fn agent_owner_id(session: &SessionInfo) -> Option<&AgentSessionId> {
    match &session.owner {
        SessionOwner::Agent { agent_session_id } => Some(agent_session_id),
        SessionOwner::Ui { .. } | SessionOwner::Mcp | SessionOwner::Service { .. } => None,
    }
}

/// Map only Agents still Active and still pointing to the same Exited CLI to the legacy AgentFinished notification.
///
/// @author kongweiguang
fn agent_notification_for(
    identity: &AgentCompletionIdentity,
    view: &AgentSessionView,
    observed: &SessionInfo,
    duration: Duration,
) -> Option<DesktopNotificationEvent> {
    // AgentSessionService advances naturally exited Active records to Stale; only when the view still points to
    // the same naturally exited runtime may Stale enter notifications, so old processes do not affect new runs.
    let view_terminal = view.terminal.as_ref()?;
    if !matches!(
        view.session.status,
        AgentSessionStatus::Active | AgentSessionStatus::Stale
    ) || view.resume_recovery.is_some()
        || view.session.agent_session_id != identity.agent_session_id
        || view_terminal.session_id != identity.session_id
    {
        return None;
    }
    let expected_owner = SessionOwner::Agent {
        agent_session_id: identity.agent_session_id.clone(),
    };
    if observed.lifecycle != SessionLifecycle::Exited
        || observed.exit_status.is_none()
        || observed.owner != expected_owner
        || view_terminal.lifecycle != SessionLifecycle::Exited
        || view_terminal.exit_status.is_none()
        || view_terminal.owner != expected_owner
        || observed.session_id != identity.session_id
    {
        return None;
    }
    let exit_code = observed.exit_status.as_ref()?.code;
    Some(DesktopNotificationEvent::AgentFinished {
        agent_name: notification_agent_name(&view.session.title),
        exit_code,
        duration,
        importance: None,
    })
}

/// Limit control characters and length of user session titles; credentials and path text are still sanitized by the unified notification service.
///
/// @author kongweiguang
fn notification_agent_name(title: &str) -> String {
    let name = title
        .chars()
        .filter(|character| !character.is_control())
        .take(72)
        .collect::<String>();
    let name = name.trim();
    if name.is_empty() {
        "Agent".to_owned()
    } else {
        name.to_owned()
    }
}

/// Query the Agent's authoritative session view and send a real exit notification; system failures only keep retry state without changing the Agent result.
///
/// @author kongweiguang
async fn deliver_agent_notifications(
    sessions: &Arc<dyn SessionService>,
    agents: &Arc<dyn AgentService>,
    notifications: &Arc<DesktopNotificationService>,
    tracker: &mut AgentNotificationTracker,
    snapshot: Vec<SessionInfo>,
    cancellation: &CancellationToken,
) {
    let observed_at = Instant::now();
    let candidates = tracker.observe_snapshot(&snapshot, observed_at);
    for candidate in candidates {
        if cancellation.is_cancelled() {
            return;
        }
        let current = match tokio::select! {
            biased;
            _ = cancellation.cancelled() => return,
            result = agents.get(
                candidate.identity.agent_session_id.clone(),
                cancellation.child_token(),
            ) => result,
        } {
            Ok(view) => view,
            Err(error) => {
                if cancellation.is_cancelled() {
                    return;
                }
                if error.public_code() == PublicErrorCode::NotFound {
                    tracker.mark_processed(&candidate.identity);
                    continue;
                }
                tracing::warn!(
                    event = "AGENT_COMPLETION_VIEW_FAILED",
                    code = error.public_code().as_str()
                );
                tracker.back_off_after_failure(&candidate.identity, Instant::now());
                continue;
            }
        };
        if cancellation.is_cancelled() {
            return;
        }

        let observed = match tokio::select! {
            biased;
            _ = cancellation.cancelled() => return,
            result = sessions.list(SessionFilter {
                owner: Some(SessionOwner::Agent {
                    agent_session_id: candidate.identity.agent_session_id.clone(),
                }),
                target: None,
            }) => result,
        } {
            Ok(current) => current
                .into_iter()
                .find(|item| item.session_id == candidate.identity.session_id),
            Err(error) => {
                if cancellation.is_cancelled() {
                    return;
                }
                tracing::warn!(
                    event = "AGENT_COMPLETION_SESSION_REVALIDATION_FAILED",
                    code = error.public_code().as_str()
                );
                tracker.back_off_after_failure(&candidate.identity, Instant::now());
                continue;
            }
        };
        let Some(observed) = observed else {
            tracker.mark_processed(&candidate.identity);
            continue;
        };
        let Some(event) =
            agent_notification_for(&candidate.identity, &current, &observed, candidate.duration)
        else {
            // Archive, close, owner change, or pending-confirmation recovery are not valid sources for natural-completion notifications.
            tracker.mark_processed(&candidate.identity);
            continue;
        };
        let visibility = match notifications.window_visibility() {
            Ok(visibility) => visibility,
            Err(error) => {
                tracing::warn!(
                    event = "WINDOW_VISIBILITY_UNAVAILABLE",
                    code = error.public_code().as_str()
                );
                WindowVisibility::Foreground
            }
        };
        if cancellation.is_cancelled() {
            return;
        }
        match notifications.notify(event, visibility).await {
            Ok(_) => tracker.mark_processed(&candidate.identity),
            Err(error) => {
                tracing::warn!(
                    event = "AGENT_COMPLETION_NOTIFICATION_FAILED",
                    code = error.public_code().as_str()
                );
                tracker.back_off_after_failure(&candidate.identity, Instant::now());
            }
        }
    }
}

/// Rebuild SFTP terminal states from the authoritative queue snapshot, never resending historical completions when broadcast events are dropped.
///
/// @author kongweiguang
async fn deliver_transfer_notifications(
    transfers: &TransferService,
    hosts: &HostManagementService,
    notifications: &Arc<DesktopNotificationService>,
    active_since: &mut HashMap<TransferId, Instant>,
    handled: &mut HashSet<TransferId>,
    cancellation: &CancellationToken,
) {
    let summaries = transfers.list().await;
    let current_ids = summaries
        .iter()
        .map(|summary| summary.id.clone())
        .collect::<HashSet<_>>();
    active_since.retain(|id, _| current_ids.contains(id));
    handled.retain(|id| current_ids.contains(id));
    let observed_at = Instant::now();

    for summary in summaries {
        if cancellation.is_cancelled() {
            return;
        }
        if !is_terminal(summary.status) {
            active_since
                .entry(summary.id.clone())
                .or_insert(observed_at);
            continue;
        }
        if summary.cleanup_pending || !handled.insert(summary.id.clone()) {
            continue;
        }

        let Some(host_ids) = sftp_host_ids(&summary) else {
            active_since.remove(&summary.id);
            continue;
        };
        let duration = active_since
            .remove(&summary.id)
            .map(|started| observed_at.saturating_duration_since(started))
            .unwrap_or(Duration::ZERO);
        let host_label = resolve_host_label(hosts, &host_ids).await;
        if cancellation.is_cancelled() {
            return;
        }
        let Some(event) = notification_for(&summary, duration, host_label) else {
            continue;
        };
        let visibility = match notifications.window_visibility() {
            Ok(visibility) => visibility,
            Err(error) => {
                tracing::warn!(
                    event = "WINDOW_VISIBILITY_UNAVAILABLE",
                    code = error.public_code().as_str()
                );
                WindowVisibility::Foreground
            }
        };
        if cancellation.is_cancelled() {
            return;
        }
        if let Err(error) = notifications.notify(event, visibility).await {
            tracing::warn!(
                event = "SFTP_TRANSFER_NOTIFICATION_FAILED",
                code = error.public_code().as_str()
            );
        }
    }
}

/// The queue notifies only terminal states; cancel, skip, and unchanged are user choices or normal outcomes, not failures.
fn is_terminal(status: TransferStatus) -> bool {
    matches!(
        status,
        TransferStatus::Succeeded
            | TransferStatus::Skipped
            | TransferStatus::Unchanged
            | TransferStatus::Failed
            | TransferStatus::Cancelled
    )
}

/// Only file tasks with an SSH/SFTP Remote endpoint and not involving containers belong to the legacy SFTP notification family.
fn sftp_host_ids(summary: &TransferSummary) -> Option<Vec<HostId>> {
    let mut host_ids = Vec::with_capacity(2);
    for endpoint in [&summary.request.source, &summary.request.destination] {
        match endpoint {
            FileEndpoint::Remote { host_id, .. } => {
                if !host_ids.contains(host_id) {
                    host_ids.push(host_id.clone());
                }
            }
            FileEndpoint::Container { .. } => return None,
            FileEndpoint::Local { .. } => {}
        }
    }
    (!host_ids.is_empty()).then_some(host_ids)
}

/// Organize prompts with host config display names; missing or corrupted host config does not block result notifications and exposes no paths.
async fn resolve_host_label(hosts: &HostManagementService, host_ids: &[HostId]) -> Option<String> {
    let mut labels = Vec::with_capacity(host_ids.len());
    for host_id in host_ids {
        match hosts.load_host(host_id).await {
            Ok(Some(host)) if !host.name.trim().is_empty() => labels.push(host.name),
            Ok(Some(_)) | Ok(None) => {}
            Err(error) => tracing::warn!(
                event = "SFTP_NOTIFICATION_HOST_LABEL_FAILED",
                code = error.public_code().as_str()
            ),
        }
    }
    (!labels.is_empty()).then(|| labels.join(" → "))
}

/// Map notifiable terminal states to existing application events, presenting a single-item task as one SFTP batch.
fn notification_for(
    summary: &TransferSummary,
    duration: Duration,
    host_label: Option<String>,
) -> Option<DesktopNotificationEvent> {
    match summary.status {
        TransferStatus::Succeeded => Some(DesktopNotificationEvent::SftpBatchCompleted {
            host_label,
            total_count: 1,
            succeeded_count: Some(1),
            failed_count: Some(0),
            duration,
            importance: None,
        }),
        TransferStatus::Failed => Some(DesktopNotificationEvent::SftpTransferFailed {
            host_label,
            failed_count: 1,
            importance: None,
        }),
        TransferStatus::Queued
        | TransferStatus::Connecting
        | TransferStatus::Transferring
        | TransferStatus::WaitingForRecovery
        | TransferStatus::Committing
        | TransferStatus::Cancelling
        | TransferStatus::Skipped
        | TransferStatus::Unchanged
        | TransferStatus::Cancelled => None,
    }
}

#[cfg(test)]
#[path = "../tests/support/terminal_host_notification_unit.rs"]
mod terminal_bridge_tests;

#[cfg(test)]
#[path = "../tests/support/notification_bridge_unit.rs"]
mod tests;

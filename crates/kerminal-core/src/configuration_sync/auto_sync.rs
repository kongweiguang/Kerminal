//! Backend automatic synchronization coordinator: Subscribes to changes in configuration, debounces synchronization, and periodically silently fetches updates from the remote server.
//!
//! The coordinator is hosted within the desktop composition lifecycle. It utilizes shared
//! `ApplicationTaskExecutor` and absolute shutdown deadlines, and never operates at the UI level or
//! blocks any terminal operations.
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{
    AppError, AppResult, ConfigurationChangeService,
    configuration_changes::ConfigurationChangeMessage,
    configuration_sync::{ConfigurationSyncService, SyncOutcome},
};

/// The first silent synchronization after startup is delayed to avoid competing with the first frame of the window and initialization processes.
const STARTUP_SYNC_DELAY: Duration = Duration::from_secs(3);
/// The debounce period is set to trigger automatic synchronization when local configurations change, allowing for seamless merging of continuously edited and saved changes.
const LOCAL_CHANGE_DEBOUNCE: Duration = Duration::from_secs(5);
/// The minimum step for periodic polling and wake-up checks, used to respond to users' dynamic adjustments to synchronization frequencies.
const SCHEDULER_TICK_CAP: Duration = Duration::from_secs(30);
/// A window that persists to disk in the background to suppress the monitoring echo of its own files, preventing unnecessary polling within 5 seconds after pulling data from the remote server.
const SELF_APPLY_ECHO_SUPPRESS: Duration = Duration::from_millis(1_500);

/// Manages the handle of a single backend automatic synchronization cycle; supports external change notifications and graceful shutdown with a deadline.
pub struct AutoSyncCoordinator {
    cancellation: CancellationToken,
    local_change_notify: Arc<Notify>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl AutoSyncCoordinator {
    /// Start the background automatic synchronization cycle; whether actual network synchronization occurs is determined by the latest `SyncStatusSnapshot` real-time gate control system.
    ///
    /// @author kongweiguang
    pub fn start(
        sync_service: ConfigurationSyncService,
        changes: ConfigurationChangeService,
        runtime: &tokio::runtime::Handle,
    ) -> Self {
        let cancellation = CancellationToken::new();
        let local_change_notify = Arc::new(Notify::new());
        let task_cancel = cancellation.clone();
        let task_notify = Arc::clone(&local_change_notify);
        let handle = runtime.spawn(async move {
            run_auto_sync_loop(sync_service, changes, task_notify, task_cancel).await;
        });
        Self {
            cancellation,
            local_change_notify,
            task: Some(handle),
        }
    }

    /// Explicitly indicates that there are changes in the local system that require debounce synchronization (such as Vault secrets or preference updates).
    pub fn notify_local_change(&self) {
        self.local_change_notify.notify_one();
    }

    /// Cancel before the shared resource closure deadline and wait for the background loop to exit; if there is a timeout, keep the handle instead of pretending it has been reclaimed.
    ///
    /// @author kongweiguang
    pub async fn shutdown_until(&mut self, deadline: Instant) -> AppResult<()> {
        self.cancellation.cancel();
        let Some(handle) = self.task.as_mut() else {
            return Ok(());
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            if handle.is_finished() {
                let _ = self.task.take();
                return Ok(());
            }
            return Err(AppError::timeout("等待自动同步协调器关闭超时"));
        }
        match tokio::time::timeout(remaining, handle).await {
            Ok(_) => {
                self.task = None;
                Ok(())
            }
            Err(_) => Err(AppError::timeout("等待自动同步协调器关闭超时")),
        }
    }
}

/// It debounces the initial synchronization of driver startup, as well as changes to the debounce synchronization and timing cycles for pulling single-flight events.
async fn run_auto_sync_loop(
    sync_service: ConfigurationSyncService,
    changes: ConfigurationChangeService,
    local_change_notify: Arc<Notify>,
    cancellation: CancellationToken,
) {
    let mut subscription = changes.subscribe();
    let mut debounce_deadline: Option<tokio::time::Instant> =
        Some(tokio::time::Instant::now() + STARTUP_SYNC_DELAY);
    let mut last_attempt = Instant::now();
    let mut suppress_echo_until: Option<Instant> = None;

    loop {
        if cancellation.is_cancelled() {
            break;
        }
        let poll_interval = resolve_poll_interval(&sync_service).await;
        let next_periodic = last_attempt + poll_interval;
        let now_std = Instant::now();
        let periodic_wait = next_periodic
            .saturating_duration_since(now_std)
            .min(SCHEDULER_TICK_CAP);
        let wake_at = match debounce_deadline {
            Some(debounce) => debounce.min(tokio::time::Instant::now() + periodic_wait),
            None => tokio::time::Instant::now() + periodic_wait,
        };

        tokio::select! {
            biased;
            _ = cancellation.cancelled() => break,
            message = subscription.recv(cancellation.clone()) => {
                let in_echo_window = suppress_echo_until
                    .is_some_and(|until| Instant::now() < until);
                match message {
                    ConfigurationChangeMessage::Changed(event) => {
                        if !in_echo_window
                            && (event.relative_paths.iter().any(|path| is_syncable_watch_path(path))
                                || event.full_rescan_required)
                        {
                            debounce_deadline = Some(tokio::time::Instant::now() + LOCAL_CHANGE_DEBOUNCE);
                        }
                    }
                    ConfigurationChangeMessage::RescanRequired => {
                        if !in_echo_window {
                            debounce_deadline = Some(tokio::time::Instant::now() + LOCAL_CHANGE_DEBOUNCE);
                        }
                    }
                    ConfigurationChangeMessage::Cancelled | ConfigurationChangeMessage::Closed => {
                        break;
                    }
                }
            }
            _ = local_change_notify.notified() => {
                debounce_deadline = Some(tokio::time::Instant::now() + LOCAL_CHANGE_DEBOUNCE);
            }
            _ = tokio::time::sleep_until(wake_at) => {
                let due_debounce = debounce_deadline
                    .is_some_and(|deadline| tokio::time::Instant::now() >= deadline);
                let due_periodic = Instant::now() >= last_attempt + poll_interval;
                if due_debounce || due_periodic {
                    debounce_deadline = None;
                    last_attempt = Instant::now();
                    if try_background_sync(&sync_service, cancellation.clone()).await {
                        suppress_echo_until = Some(Instant::now() + SELF_APPLY_ECHO_SUPPRESS);
                    }
                }
            }
        }
    }
}

/// Debounce is only applied to configurations and credential paths that may be involved in synchronization. Logs, internal synchronization status, and caches are ignored.
fn is_syncable_watch_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let normalized = normalized.trim_start_matches("./").trim_start_matches('/');
    normalized == "settings.toml"
        || normalized == "secrets/vault.toml"
        || normalized.starts_with("hosts/")
        || normalized.starts_with("profiles/")
        || normalized.starts_with("snippets/")
        || normalized.starts_with("workflows/")
}

/// Read the current synchronization cycle configuration; if it is not enabled or reading fails, revert to a secure long interval.
async fn resolve_poll_interval(sync_service: &ConfigurationSyncService) -> Duration {
    match sync_service.status().await {
        Ok(status) if status.enabled && status.preferences.schedule.auto_sync => {
            Duration::from_secs(u64::from(status.preferences.schedule.interval_minutes) * 60)
        }
        _ => Duration::from_secs(15 * 60),
    }
}

/// The background silent synchronization only occurs when the following conditions are met: synchronization is enabled, automatic synchronization is activated, the device is writable, there are no pending conflicts, and no unknown results have been encountered.
///
/// Returning `true` indicates that the synchronization operation successfully wrote or deleted the configuration files on the local disk. This allows the caller to reduce the burden of monitoring their own files.
async fn try_background_sync(
    sync_service: &ConfigurationSyncService,
    cancellation: CancellationToken,
) -> bool {
    let Ok(status) = sync_service.status().await else {
        return false;
    };
    if !status.enabled
        || !status.preferences.schedule.auto_sync
        || !status.writable
        || status.outcome_unknown
        || !status.conflicts.is_empty()
    {
        return false;
    }
    match sync_service.try_background_synchronize(cancellation).await {
        Ok(Some(report)) => {
            if matches!(
                report.outcome,
                SyncOutcome::Succeeded | SyncOutcome::Conflict | SyncOutcome::OutcomeUnknown
            ) {
                tracing::info!(
                    event = "AUTO_SYNC_COMPLETED",
                    outcome = ?report.outcome,
                    uploaded = report.uploaded_count,
                    downloaded = report.downloaded_count,
                    conflicts = report.conflict_count,
                );
            }
            report.outcome == SyncOutcome::Succeeded
                && (report.downloaded_count > 0 || report.deleted_count > 0)
        }
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(
                event = "AUTO_SYNC_FAILED",
                code = error.public_code().as_str(),
            );
            false
        }
    }
}

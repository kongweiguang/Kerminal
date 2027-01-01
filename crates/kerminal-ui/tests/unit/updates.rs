// @author kongweiguang
//! This operation updates the interface in a pure format, without creating any windows or triggering any additional effects.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context as TaskContext, Poll, Waker},
};

use kerminal_application::updates::{
    DownloadedUpdate, DownloadedUpdateId, UpdateCandidate, UpdateCandidateId, UpdateInstallResult,
    UpdateProgress,
};
use kerminal_application::{
    AppError, AppResult,
    platform::{
        DesktopNotificationService, NotificationDisposition, NotificationPayload, NotificationPort,
        WindowVisibility,
    },
    preferences::settings::DesktopNotificationSettings,
};

use super::{
    SettingsInstallStep, UpdatePanelState,
    about::{APP_VERSION, LICENSE_SPDX, LICENSE_TEXT, PROJECT_REPOSITORY, repository_url},
    can_check_for_updates, can_exit_after_install_failure, can_retry_host_install, format_progress,
    listener_recovery_failure_matches, localized, notification_candidate_for_check,
    notify_update_available, restart_failure_matches,
    settings::{idle_update_status_label, settings_check_allowed},
    settings_install_step, take_check_operation, take_settings_auto_install_after_download,
    update_notification_diagnostic,
};

#[derive(Default)]
struct FakeNotificationPort {
    calls: AtomicUsize,
    payloads: Mutex<Vec<NotificationPayload>>,
    fail: bool,
}

impl NotificationPort for FakeNotificationPort {
    /// This fake port immediately takes effect, allowing testing of real-service strategies without requiring the activation of the OS or Tokio runtime.
    fn send<'port, 'async_trait>(
        &'port self,
        payload: NotificationPayload,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'async_trait>>
    where
        'port: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.fail {
                return Err(AppError::infrastructure("测试通知发送失败"));
            }
            self.payloads
                .lock()
                .expect("lock fake notification payloads")
                .push(payload);
            Ok(())
        })
    }
}

/// Use a one-time instant poll to drive the fake adapter that isn’t suspended. Testing can be done without relying on real system notifications or the runtime environment.
///
/// @author kongweiguang
fn poll_immediate<F: Future>(future: F) -> F::Output {
    let mut context = TaskContext::from_waker(Waker::noop());
    let mut future = Box::pin(future);
    match future.as_mut().poll(&mut context) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("fake notification future must complete immediately"),
    }
}

/// The real policy for enabling background notifications is only applied to the service. The visibility of the verification window is still managed by this service.
fn notification_service(
    port: Arc<FakeNotificationPort>,
    enabled: bool,
) -> DesktopNotificationService {
    let service = DesktopNotificationService::new(
        port,
        DesktopNotificationSettings {
            enabled,
            background_only: true,
            ..DesktopNotificationSettings::default()
        },
    );
    service
        .set_window_visibility(WindowVisibility::Hidden)
        .expect("set hidden notification visibility");
    service
}

/// Create UI candidates that do not include URLs or signatures. These candidates are used to verify that the notification payload is correctly associated with the status information.
fn update_candidate(version: &str) -> UpdateCandidate {
    UpdateCandidate {
        id: UpdateCandidateId::new(),
        version: version.to_owned(),
        notes: None,
        published_at: None,
    }
}

/// Construct a downloaded handle that does not trigger installation actions, used to verify the binding of the host receipt identity.
fn downloaded_update(id: DownloadedUpdateId) -> DownloadedUpdate {
    DownloadedUpdate {
        id,
        version: "0.4.2".to_owned(),
    }
}

#[test]
/// When the progress exceeds the total amount stated by the server, a safe 100% indicator and readable units will still be displayed.
fn known_total_formats_bytes_and_clamps_percentage() {
    let text = format_progress(UpdateProgress {
        received_bytes: 2 * 1024,
        total_bytes: Some(1024),
    });

    assert_eq!(text, "100% · 2.0 KiB / 1.0 KiB");
}

#[test]
/// Unknown or zero totals cannot be divided by zero, nor can percentages be fabricated.
fn unknown_or_zero_total_uses_received_bytes_only() {
    assert_eq!(
        format_progress(UpdateProgress {
            received_bytes: 512,
            total_bytes: None,
        }),
        format!("{} 512 B", localized("已接收", "Received"))
    );
    assert_eq!(
        format_progress(UpdateProgress {
            received_bytes: 512,
            total_bytes: Some(0),
        }),
        format!("{} 512 B", localized("已接收", "Received"))
    );
}

#[test]
/// The About metadata must come from the current Cargo package. The license text, on the other hand, must be located in the LICENSE file at the root of the repository.
fn about_metadata_uses_package_values_and_embedded_root_license() {
    assert_eq!(APP_VERSION, env!("CARGO_PKG_VERSION"));
    assert_eq!(LICENSE_SPDX, env!("CARGO_PKG_LICENSE"));
    assert_eq!(PROJECT_REPOSITORY, env!("CARGO_PKG_REPOSITORY"));
    assert!(repository_url().is_some());
    assert!(
        LICENSE_TEXT
            .trim_start()
            .starts_with("GNU GENERAL PUBLIC LICENSE")
    );
}

#[test]
/// If the restart fails, only the corresponding RestartPending entries can be overwritten. The newly updated or outdated states cannot be changed.
fn restart_failure_requires_the_matching_pending_update() {
    let update_id = DownloadedUpdateId::new();
    let other_id = DownloadedUpdateId::new();
    let pending = UpdatePanelState::RestartPending(downloaded_update(update_id));
    let ready = UpdatePanelState::ReadyToInstall(downloaded_update(update_id));

    assert!(restart_failure_matches(&pending, update_id));
    assert!(!restart_failure_matches(&pending, other_id));
    assert!(!restart_failure_matches(&ready, update_id));
}

#[test]
/// The listener recovery failed. Only the handle being installed is bound, and forced to exit the manual recovery process instead of retrying.
fn listener_recovery_failure_disables_install_retry() {
    let update_id = DownloadedUpdateId::new();
    let other_id = DownloadedUpdateId::new();
    let installing = UpdatePanelState::Installing(downloaded_update(update_id));
    let host_failed = UpdatePanelState::HostRecoveryFailed {
        update: downloaded_update(update_id),
        original_result: UpdateInstallResult::NotStarted(AppError::unsupported("test")),
        safe_message: "listener restore failed".to_owned(),
    };
    let safely_retryable = UpdatePanelState::StoppedUpdateFailed {
        update: downloaded_update(update_id),
        can_retry: true,
    };

    assert!(listener_recovery_failure_matches(&installing, update_id));
    assert!(!listener_recovery_failure_matches(&installing, other_id));
    assert!(!listener_recovery_failure_matches(
        &UpdatePanelState::RestartPending(downloaded_update(update_id)),
        update_id
    ));
    assert!(!can_retry_host_install(&host_failed));
    assert!(can_exit_after_install_failure(&host_failed));
    assert!(can_retry_host_install(&safely_retryable));
}

#[test]
/// Only those candidates that have not been canceled will generate notifications. None, errors, and canceled candidates do not trigger any system alerts.
fn only_a_current_successful_candidate_is_eligible_for_notification() {
    let candidate = update_candidate("0.4.2");
    let available: AppResult<Option<UpdateCandidate>> = Ok(Some(candidate.clone()));
    let no_update: AppResult<Option<UpdateCandidate>> = Ok(None);
    let failed: AppResult<Option<UpdateCandidate>> = Err(AppError::infrastructure("检查失败"));

    assert_eq!(
        notification_candidate_for_check(&available, false),
        Some(candidate)
    );
    assert!(notification_candidate_for_check(&available, true).is_none());
    assert!(notification_candidate_for_check(&no_update, false).is_none());
    assert!(notification_candidate_for_check(&failed, false).is_none());
}

#[test]
/// The checked receipts can only be consumed once. Older or duplicate receipts will no longer trigger notification tasks.
fn check_operation_generation_is_matched_and_consumed_once() {
    let state = UpdatePanelState::Checking;
    let mut active_generation = Some(17);

    assert!(!take_check_operation(&mut active_generation, &state, 16));
    assert_eq!(active_generation, Some(17));
    assert!(take_check_operation(&mut active_generation, &state, 17));
    assert_eq!(active_generation, None);
    assert!(!take_check_operation(&mut active_generation, &state, 17));
}

#[test]
/// The actual UpdateAvailable notification continues to utilize the service’s visibility and preference filtering mechanisms, while also transmitting a masked version summary.
fn sends_update_available_payload_through_the_shared_notification_service() {
    let port = Arc::new(FakeNotificationPort::default());
    let service = notification_service(port.clone(), true);

    let disposition = poll_immediate(notify_update_available(&service, "0.4.2"))
        .expect("submit update notification");

    assert_eq!(disposition, NotificationDisposition::Submitted);
    assert_eq!(port.calls.load(Ordering::Relaxed), 1);
    let payloads = port.payloads.lock().expect("read fake payloads");
    assert_eq!(payloads.len(), 1);
    assert_eq!(payloads[0].title, "Kerminal 更新可用");
    assert_eq!(payloads[0].body, "版本 0.4.2 已可用。");
}

#[test]
/// When users disable notifications, the shared service will perform the actual filtering process, without involving the platform’s API.
fn disabled_notification_settings_do_not_call_the_platform_port() {
    let port = Arc::new(FakeNotificationPort::default());
    let service = notification_service(port.clone(), false);

    let disposition = poll_immediate(notify_update_available(&service, "0.4.2"))
        .expect("disabled notification is a successful policy result");

    assert_eq!(disposition, NotificationDisposition::Disabled);
    assert_eq!(port.calls.load(Ordering::Relaxed), 0);
}

#[test]
/// OS notification failed, and security diagnostics are still retained. However, the current availability status and version information remain unchanged.
fn notification_failure_keeps_the_update_candidate_unchanged() {
    let candidate = update_candidate("0.4.2");
    let state = UpdatePanelState::Available(candidate.clone());
    let generation = 23;
    let port = Arc::new(FakeNotificationPort {
        fail: true,
        ..FakeNotificationPort::default()
    });
    let service = notification_service(port.clone(), true);

    let result = poll_immediate(notify_update_available(&service, &candidate.version));
    let diagnostic = update_notification_diagnostic(
        Some((generation, candidate.id)),
        generation,
        candidate.id,
        &result,
    );
    let stale_diagnostic = update_notification_diagnostic(
        Some((generation, candidate.id)),
        generation + 1,
        candidate.id,
        &result,
    );

    assert_eq!(port.calls.load(Ordering::Relaxed), 1);
    assert_eq!(diagnostic.as_deref(), Some("测试通知发送失败"));
    assert!(stale_diagnostic.is_none());
    match state {
        UpdatePanelState::Available(current) => assert_eq!(current, candidate),
        _ => panic!("notification failure must preserve the available candidate"),
    }
}

#[test]
/// Only those available candidates for download will be installed after verification. Packages that have already been verified will be installed directly. Transactions with other statuses will not be rerun.
fn about_install_action_selects_one_safe_update_step() {
    let available = UpdatePanelState::Available(update_candidate("0.4.2"));
    let verified = UpdatePanelState::ReadyToInstall(downloaded_update(DownloadedUpdateId::new()));
    let downloading = UpdatePanelState::Downloading(update_candidate("0.4.2"));

    assert_eq!(
        settings_install_step(&available),
        SettingsInstallStep::DownloadThenInstall
    );
    assert_eq!(
        settings_install_step(&verified),
        SettingsInstallStep::InstallVerified
    );
    assert_eq!(
        settings_install_step(&downloading),
        SettingsInstallStep::Ignore
    );
}

#[test]
/// Single-step installation automatically enters the Root installation mode only after the handle requested and downloaded has been verified as valid.
fn about_install_consumes_request_and_continues_only_after_verified_download_success() {
    let verified = Ok(downloaded_update(DownloadedUpdateId::new()));
    let failed: AppResult<DownloadedUpdate> = Err(AppError::infrastructure("下载失败"));
    let cancelled: AppResult<DownloadedUpdate> = Err(AppError::cancelled("下载取消"));
    let mut requested = true;
    let mut failed_request = true;
    let mut cancelled_request = true;

    assert!(take_settings_auto_install_after_download(
        &mut requested,
        false,
        &verified
    ));
    assert!(!requested);
    assert!(!take_settings_auto_install_after_download(
        &mut failed_request,
        false,
        &failed
    ));
    assert!(!failed_request);
    assert!(!take_settings_auto_install_after_download(
        &mut cancelled_request,
        true,
        &verified
    ));
    assert!(!cancelled_request);
    assert!(!take_settings_auto_install_after_download(
        &mut cancelled_request,
        true,
        &cancelled
    ));
}

#[test]
/// Manual checks cannot replace the verified packages that are currently being installed, and they also cannot override packages that are currently unavailable or in use.
fn about_update_check_preserves_staged_packages_and_terminal_states() {
    let available = UpdatePanelState::Available(update_candidate("0.4.2"));
    let verified = UpdatePanelState::ReadyToInstall(downloaded_update(DownloadedUpdateId::new()));
    let restarting = UpdatePanelState::RestartPending(downloaded_update(DownloadedUpdateId::new()));

    assert!(settings_check_allowed(&available, true, false));
    assert!(!settings_check_allowed(&available, false, false));
    assert!(!settings_check_allowed(&available, true, true));
    assert!(!settings_check_allowed(&verified, true, false));
    assert!(!settings_check_allowed(&restarting, true, false));
    assert!(can_check_for_updates(&available));
    assert!(!can_check_for_updates(&verified));
    assert!(!can_check_for_updates(&restarting));
}

#[test]
/// The check for the configured update source has failed. This situation can still be retried without causing false alarms indicating that the source is unavailable for installation purposes.
fn idle_update_status_distinguishes_failure_from_unavailable_service() {
    assert_eq!(
        idle_update_status_label(true, true),
        localized("失败", "Failed")
    );
    assert_eq!(
        idle_update_status_label(false, true),
        localized("不可用", "Unavailable")
    );
    assert_eq!(
        idle_update_status_label(true, false),
        localized("可检查", "Ready to check")
    );
}

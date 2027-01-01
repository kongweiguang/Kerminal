//! The independent testing of desktop platform policies does not require the creation of native windows or access to operating system settings.
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use kerminal_application::{
    AppError, PublicErrorCode,
    platform::{
        DesktopNotificationEvent, DesktopNotificationService, ExternalActivation,
        ExternalProtocolPort, ExternalProtocolService, ExternalProtocolStatus,
        NotificationDisposition, NotificationPayload, NotificationPort, WindowVisibility,
    },
    preferences::settings::DesktopNotificationSettings as PreferenceNotificationSettings,
};

#[derive(Default)]
struct FakeNotificationPort {
    sent: Mutex<Vec<NotificationPayload>>,
    fail_once: Mutex<bool>,
}

#[async_trait]
impl NotificationPort for FakeNotificationPort {
    /// The testing phase involves capturing the final text processed by the adapter, in order to verify that the masking and other processing steps are carried out correctly. This process does not rely on Windows Toast or Linux D-Bus mechanisms.
    async fn send(&self, payload: NotificationPayload) -> kerminal_application::AppResult<()> {
        let mut fail_once = self.fail_once.lock().expect("fake notification lock");
        if *fail_once {
            *fail_once = false;
            return Err(AppError::infrastructure("模拟通知服务故障"));
        }
        drop(fail_once);
        self.sent
            .lock()
            .expect("fake notification lock")
            .push(payload);
        Ok(())
    }
}

struct FakeExternalProtocolPort {
    status: Mutex<ExternalProtocolStatus>,
    registration_conflict: Mutex<bool>,
    registration_outcome_unknown: Mutex<bool>,
    panic_on_status: Mutex<bool>,
    panic_after_registration: Mutex<bool>,
}

impl FakeExternalProtocolPort {
    /// The protocol connection status during isolation testing is not affected by real-user registry or system settings.
    ///
    /// @author kongweiguang
    fn new() -> Self {
        Self {
            status: Mutex::new(ExternalProtocolStatus {
                supported: true,
                registered: false,
            }),
            registration_conflict: Mutex::new(false),
            registration_outcome_unknown: Mutex::new(false),
            panic_on_status: Mutex::new(false),
            panic_after_registration: Mutex::new(false),
        }
    }
}

impl ExternalProtocolPort for FakeExternalProtocolPort {
    /// Returns a fake current state and supports injection of worker panics, which is used to verify the typed mapping of JoinError.
    ///
    /// @author kongweiguang
    fn status(&self) -> kerminal_application::AppResult<ExternalProtocolStatus> {
        if *self.panic_on_status.lock().expect("fake status panic lock") {
            panic!("simulated external protocol status worker panic");
        }
        Ok(*self.status.lock().expect("fake protocol status lock"))
    }

    /// Simulate explicit registration, conflicts, and worker panics after writing data. This ensures that unknown results can be confirmed through independent state readings.
    ///
    /// @author kongweiguang
    fn register_for_current_user(&self) -> kerminal_application::AppResult<ExternalProtocolStatus> {
        if *self
            .registration_conflict
            .lock()
            .expect("fake protocol conflict lock")
        {
            return Err(AppError::conflict("kerminal:// 被其他程序占用"));
        }
        let mut status = self.status.lock().expect("fake protocol status lock");
        status.registered = true;
        if *self
            .registration_outcome_unknown
            .lock()
            .expect("fake protocol unknown lock")
        {
            return Err(AppError::outcome_unknown("模拟注册后回执丢失"));
        }
        let receipt = *status;
        drop(status);
        if *self
            .panic_after_registration
            .lock()
            .expect("fake protocol panic lock")
        {
            panic!("simulated external protocol worker panic after write");
        }
        Ok(receipt)
    }

    /// Logging out only updates the device’s status to “fake” mode, ensuring that no calls are made to the platform’s registry adapter during testing.
    ///
    /// @author kongweiguang
    fn unregister_for_current_user(
        &self,
    ) -> kerminal_application::AppResult<ExternalProtocolStatus> {
        let mut status = self.status.lock().expect("fake protocol status lock");
        status.registered = false;
        Ok(*status)
    }
}

/// Single-instance IPC loads accept valid parameters, and reject any data that exceeds the allowed limit or contains NUL characters.
#[test]
fn external_activation_is_bounded_and_redacted_in_debug() {
    let activation = ExternalActivation {
        arguments: vec!["kerminal://ssh?token=secret-value".to_owned()],
        working_directory: Some("C:\\Users\\Alice\\Work".to_owned()),
    };
    activation.validate().expect("valid launch request");
    let debug = format!("{activation:?}");
    assert!(!debug.contains("secret-value"));
    assert!(!debug.contains("Alice"));

    let too_many_arguments = ExternalActivation {
        arguments: vec!["arg".to_owned(); 129],
        working_directory: None,
    };
    assert!(too_many_arguments.validate().is_err());
    let nul_argument = ExternalActivation {
        arguments: vec!["unsafe\0argument".to_owned()],
        working_directory: None,
    };
    assert!(nul_argument.validate().is_err());
}

/// The registration and cancellation receipts for typed services are obtained from read-back of fake status data, without accessing the operating system protocol settings.
///
/// @author kongweiguang
#[tokio::test]
async fn external_protocol_service_returns_read_back_state() {
    let port = Arc::new(FakeExternalProtocolPort::new());
    let service = ExternalProtocolService::new(port.clone());

    assert!(
        !service
            .status()
            .await
            .expect("initial fake status")
            .registered
    );
    assert!(
        service
            .enable_for_current_user()
            .await
            .expect("fake registration")
            .registered
    );
    assert!(
        !service
            .disable_for_current_user()
            .await
            .expect("fake unregistration")
            .registered
    );
}

/// Conflicts involving fake external handlers must be preserved in their original state and reported as clearly defined type-related errors.
///
/// @author kongweiguang
#[tokio::test]
async fn external_protocol_service_preserves_conflicting_handler() {
    let port = Arc::new(FakeExternalProtocolPort::new());
    *port
        .registration_conflict
        .lock()
        .expect("fake protocol conflict lock") = true;
    let service = ExternalProtocolService::new(port.clone());

    let error = service
        .enable_for_current_user()
        .await
        .expect_err("a different handler must not be replaced");
    assert_eq!(error.public_code(), PublicErrorCode::Conflict);
    assert!(
        !service
            .status()
            .await
            .expect("fake status remains readable")
            .registered
    );
}

/// Unknown reply messages are not disguised as successful responses. The subsequent status information only indicates the current state, and does not modify the original category of the reply message.
///
/// @author kongweiguang
#[tokio::test]
async fn external_protocol_service_preserves_unknown_operation_result() {
    let port = Arc::new(FakeExternalProtocolPort::new());
    *port
        .registration_outcome_unknown
        .lock()
        .expect("fake protocol unknown lock") = true;
    let service = ExternalProtocolService::new(port);

    let error = service
        .enable_for_current_user()
        .await
        .expect_err("a lost receipt stays unknown");
    assert_eq!(error.public_code(), PublicErrorCode::OutcomeUnknown);
    assert!(
        service
            .status()
            .await
            .expect("read current fake state")
            .registered
    );
}

/// When the worker crashes and returns an infrastructure error, if the registered worker crashes after writing data, it must return an unknown result and support read-back.
///
/// @author kongweiguang
#[tokio::test]
async fn external_protocol_service_classifies_blocking_worker_panics() {
    let status_port = Arc::new(FakeExternalProtocolPort::new());
    *status_port
        .panic_on_status
        .lock()
        .expect("fake status panic lock") = true;
    let status_error = ExternalProtocolService::new(status_port)
        .status()
        .await
        .expect_err("a panicking status worker must not appear successful");
    assert_eq!(status_error.public_code(), PublicErrorCode::Infrastructure);

    let write_port = Arc::new(FakeExternalProtocolPort::new());
    *write_port
        .panic_after_registration
        .lock()
        .expect("fake protocol panic lock") = true;
    let write_service = ExternalProtocolService::new(write_port);
    let write_error = write_service
        .enable_for_current_user()
        .await
        .expect_err("a panicking write worker has an unknown result");
    assert_eq!(write_error.public_code(), PublicErrorCode::OutcomeUnknown);
    assert!(
        write_service
            .status()
            .await
            .expect("state remains readable after worker panic")
            .registered
    );
}

/// Notification functions are disabled by default. Once enabled, short tasks and events of low importance can be filtered out in the application window.
/// @author kongweiguang
#[tokio::test]
async fn desktop_notification_policy_respects_settings_and_visibility() {
    let adapter = Arc::new(FakeNotificationPort::default());
    let service =
        DesktopNotificationService::new(adapter.clone(), PreferenceNotificationSettings::default());
    let event = DesktopNotificationEvent::SftpBatchCompleted {
        host_label: Some("prod".to_owned()),
        total_count: 2,
        succeeded_count: Some(2),
        failed_count: Some(0),
        duration: Duration::from_secs(2),
        importance: None,
    };

    assert_eq!(
        service
            .notify(event.clone(), WindowVisibility::Hidden)
            .await
            .expect("disabled policy is a normal skip"),
        NotificationDisposition::Disabled
    );

    let foreground_settings = PreferenceNotificationSettings {
        enabled: true,
        background_only: false,
        ..PreferenceNotificationSettings::default()
    };
    service
        .update_settings(foreground_settings)
        .expect("apply current preference snapshot");
    assert_eq!(
        service
            .notify(event.clone(), WindowVisibility::Foreground)
            .await
            .expect("short event is a normal skip"),
        NotificationDisposition::ForegroundShortEvent
    );
    assert!(
        adapter
            .sent
            .lock()
            .expect("fake notification lock")
            .is_empty()
    );

    assert_eq!(
        service
            .notify(event, WindowVisibility::Hidden)
            .await
            .expect("hidden window receives the completion notice"),
        NotificationDisposition::Submitted
    );
}

/// High-priority errors can bypass the front-end time suppression mechanism; after the same event is successfully sent, it will be rechecked according to the user-defined throttle value.
#[tokio::test]
async fn desktop_notification_policy_keeps_urgent_failures_and_throttles() {
    let adapter = Arc::new(FakeNotificationPort::default());
    let settings = PreferenceNotificationSettings {
        enabled: true,
        background_only: false,
        important_only: true,
        min_duration_ms: 120_000,
        throttle_ms: 600_000,
    };
    let service = DesktopNotificationService::new(adapter.clone(), settings);
    let event = DesktopNotificationEvent::SftpTransferFailed {
        host_label: Some("prod".to_owned()),
        failed_count: 1,
        importance: None,
    };
    assert_eq!(
        service
            .notify(event.clone(), WindowVisibility::Foreground)
            .await
            .expect("high priority failure is submitted"),
        NotificationDisposition::Submitted
    );
    assert_eq!(
        service
            .notify(event, WindowVisibility::Hidden)
            .await
            .expect("duplicate notification is throttled"),
        NotificationDisposition::Throttled
    );
    assert_eq!(
        adapter.sent.lock().expect("fake notification lock").len(),
        1
    );
}

/// After the notification fails, the throttle placeholder is released. The token, password, and local user directory are hidden in the message.
#[tokio::test]
async fn notification_failure_can_retry_and_payload_is_sanitized() {
    let adapter = Arc::new(FakeNotificationPort {
        sent: Mutex::new(Vec::new()),
        fail_once: Mutex::new(true),
    });
    let settings = PreferenceNotificationSettings {
        enabled: true,
        background_only: false,
        throttle_ms: 600_000,
        ..PreferenceNotificationSettings::default()
    };
    let service = DesktopNotificationService::new(adapter.clone(), settings);
    let event = DesktopNotificationEvent::McpServerFailed {
        port: Some(9000),
        reason: Some(
            "Bearer live-token-value token=sk-abcdefghijklmnop password=hunter2 C:\\Users\\Alice\\.ssh\\id_ed25519 -----BEGIN PRIVATE KEY-----private-material-----END PRIVATE KEY-----".to_owned(),
        ),
        importance: None,
    };
    assert!(
        service
            .notify(event.clone(), WindowVisibility::Hidden)
            .await
            .is_err()
    );
    assert_eq!(
        service
            .notify(event, WindowVisibility::Hidden)
            .await
            .expect("failed send leaves retry available"),
        NotificationDisposition::Submitted
    );
    let sent = adapter.sent.lock().expect("fake notification lock");
    assert_eq!(sent.len(), 1);
    assert!(!sent[0].body.contains("hunter2"));
    assert!(!sent[0].body.contains("live-token-value"));
    assert!(!sent[0].body.contains("private-material"));
    assert!(!sent[0].body.contains("Alice"));
    assert!(sent[0].body.contains("token=[已隐藏令牌]"));
    assert!(sent[0].body.contains("[已隐藏令牌]"));
    assert!(sent[0].body.contains("[已隐藏私钥]"));
    assert!(sent[0].body.len() <= 180);
}

/// The same notification service can switch to the new policy after preferences are saved, without the need to reconfigure the platform ports.
#[tokio::test]
async fn desktop_notification_uses_updated_runtime_settings() {
    let adapter = Arc::new(FakeNotificationPort::default());
    let service =
        DesktopNotificationService::new(adapter.clone(), PreferenceNotificationSettings::default());
    let event = DesktopNotificationEvent::SftpTransferFailed {
        host_label: None,
        failed_count: 1,
        importance: None,
    };

    assert_eq!(
        service
            .notify(event.clone(), WindowVisibility::Hidden)
            .await
            .expect("disabled preferences skip the event"),
        NotificationDisposition::Disabled
    );
    service
        .update_settings(PreferenceNotificationSettings {
            enabled: true,
            background_only: false,
            ..PreferenceNotificationSettings::default()
        })
        .expect("update runtime notification policy");
    assert_eq!(
        service
            .notify(event, WindowVisibility::Hidden)
            .await
            .expect("new policy is effective immediately"),
        NotificationDisposition::Submitted
    );
    assert_eq!(
        adapter.sent.lock().expect("fake notification lock").len(),
        1
    );
}

//! Regression tests for terminal notification policy: backgrounding, thresholds, redaction, and cross-event cooldown.
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{
    AppError, AppResult,
    platform::{
        DesktopNotificationEvent, DesktopNotificationService, NotificationDisposition,
        NotificationPayload, NotificationPort, WindowVisibility,
    },
    preferences::settings::{
        DesktopNotificationSettings as PreferenceSettings, TerminalBellMode, TerminalSettings,
    },
    sessions::{
        TerminalCommandAvailability, TerminalCommandContext, TerminalCommandUnavailableReason,
        TerminalHostSignal,
    },
};
use async_trait::async_trait;
use kerminal_domain::{
    connections::RemoteShellDialect, identity::SessionId, sessions::SessionOwner,
};

/// All four signals must bind the same SessionId and current generation; reconnects or target changes must not trigger host side effects.
///
/// @author kongweiguang
#[test]
fn host_signals_reject_old_generation_and_unrelated_session_context() {
    let id = SessionId::new();
    let mut context = TerminalCommandContext {
        session_id: id.clone(),
        owner: SessionOwner::Mcp,
        session_generation: 7,
        prompt_epoch: 0,
        input_generation: 0,
        shell_dialect: RemoteShellDialect::Posix,
        prompt_ready: false,
        prompt_line_empty: false,
        alternate_screen: false,
        screen_epoch: 0,
        availability: TerminalCommandAvailability::Unavailable(
            TerminalCommandUnavailableReason::NonUiOwner,
        ),
    };
    let signals = [
        TerminalHostSignal::ClipboardWrite {
            session_id: id.clone(),
            session_generation: 7,
            text: String::new(),
        },
        TerminalHostSignal::Bell {
            session_id: id.clone(),
            session_generation: 7,
            count: 1,
        },
        TerminalHostSignal::DesktopNotification {
            session_id: id.clone(),
            session_generation: 7,
            title: None,
            body: String::new(),
        },
        TerminalHostSignal::CommandCompleted {
            session_id: id,
            session_generation: 7,
            exit_code: Some(0),
            duration_ms: 1,
        },
    ];
    assert!(
        signals
            .iter()
            .all(|signal| signal.matches_session_context(&context))
    );
    context.session_generation = 8;
    assert!(
        signals
            .iter()
            .all(|signal| !signal.matches_session_context(&context))
    );
    context.session_generation = 7;
    context.session_id = SessionId::new();
    assert!(
        signals
            .iter()
            .all(|signal| !signal.matches_session_context(&context))
    );
}

#[derive(Default)]
struct RecordingPort {
    sent: Mutex<Vec<NotificationPayload>>,
}

#[async_trait]
impl NotificationPort for RecordingPort {
    /// Record the actually delivered payload so the test verifies filtering and system notification boundaries at once.
    ///
    /// @author kongweiguang
    async fn send(&self, payload: NotificationPayload) -> AppResult<()> {
        self.sent
            .lock()
            .map_err(|_| AppError::infrastructure("测试通知锁不可用"))?
            .push(payload);
        Ok(())
    }
}

/// Terminal notifications are always background-limited; different events of the same session share at least a three-second cooldown.
///
/// @author kongweiguang
#[tokio::test]
async fn terminal_events_respect_background_policy_and_session_cooldown() {
    let port = Arc::new(RecordingPort::default());
    let service = DesktopNotificationService::new(
        port.clone(),
        PreferenceSettings {
            enabled: true,
            background_only: false,
            important_only: false,
            min_duration_ms: 1000,
            throttle_ms: 0,
        },
    );
    let terminal = TerminalSettings {
        bell_mode: TerminalBellMode::Notification,
        background_command_notify_seconds: 10,
        ..TerminalSettings::default()
    };
    service
        .update_terminal_settings(&terminal)
        .expect("terminal settings");
    let session_id = SessionId::new();
    let event = DesktopNotificationEvent::TerminalNotification {
        session_id: session_id.clone(),
        title: Some("token=abc".to_owned()),
        body: "password=secret".to_owned(),
    };
    assert_eq!(
        service
            .notify(event.clone(), WindowVisibility::Foreground)
            .await
            .expect("foreground"),
        NotificationDisposition::BackgroundOnly
    );
    assert_eq!(
        service
            .notify(event, WindowVisibility::Hidden)
            .await
            .expect("background"),
        NotificationDisposition::Submitted
    );
    assert_eq!(
        service
            .notify(
                DesktopNotificationEvent::TerminalBell {
                    session_id: session_id.clone()
                },
                WindowVisibility::Hidden
            )
            .await
            .expect("cooldown"),
        NotificationDisposition::Throttled
    );
    assert_eq!(
        service
            .notify(
                DesktopNotificationEvent::TerminalBell {
                    session_id: SessionId::new()
                },
                WindowVisibility::Hidden
            )
            .await
            .expect("other session"),
        NotificationDisposition::Submitted
    );
    let sent = port.sent.lock().expect("recordings");
    assert_eq!(sent.len(), 2);
    assert!(!sent[0].title.contains("abc"));
    assert!(!sent[0].body.contains("secret"));
}

/// When saturated, reject new keys so masses of short-lived sessions cannot crowd out the first session still protected by the three-second cooldown.
///
/// @author kongweiguang
#[tokio::test]
async fn terminal_cooldown_survives_full_reservation_table() {
    let port = Arc::new(RecordingPort::default());
    let service = DesktopNotificationService::new(
        port,
        PreferenceSettings {
            enabled: true,
            throttle_ms: 0,
            ..PreferenceSettings::default()
        },
    );
    let first = SessionId::new();
    let started = Instant::now();
    for index in 0..256 {
        let session_id = if index == 0 {
            first.clone()
        } else {
            SessionId::new()
        };
        let event = DesktopNotificationEvent::TerminalNotification {
            session_id,
            title: None,
            body: String::new(),
        };
        assert_eq!(
            service
                .notify(event, WindowVisibility::Hidden)
                .await
                .expect("reserve"),
            NotificationDisposition::Submitted
        );
    }
    let event = |session_id| DesktopNotificationEvent::TerminalNotification {
        session_id,
        title: None,
        body: String::new(),
    };
    let overflow = service
        .notify(event(SessionId::new()), WindowVisibility::Hidden)
        .await
        .expect("full");
    let original = service
        .notify(event(first), WindowVisibility::Hidden)
        .await
        .expect("original cooldown");
    // On slow machines the real cooldown may already have elapsed; a legitimate send after expiry must not be misreported as a regression.
    if started.elapsed() < Duration::from_secs(3) {
        assert_eq!(overflow, NotificationDisposition::Throttled);
        assert_eq!(original, NotificationDisposition::Throttled);
    }
}

/// Only injected terminal settings allow threshold-matching commands and notification-mode bells; zero seconds means disabled.
///
/// @author kongweiguang
#[tokio::test]
async fn terminal_command_and_bell_require_current_settings() {
    let port = Arc::new(RecordingPort::default());
    let service = DesktopNotificationService::new(
        port,
        PreferenceSettings {
            enabled: true,
            throttle_ms: 0,
            ..PreferenceSettings::default()
        },
    );
    let command = |duration_ms| DesktopNotificationEvent::TerminalCommandCompleted {
        session_id: SessionId::new(),
        exit_code: Some(0),
        duration_ms,
    };
    assert_eq!(
        service
            .notify(command(50_000), WindowVisibility::Hidden)
            .await
            .expect("unset"),
        NotificationDisposition::Disabled
    );
    let mut settings = TerminalSettings {
        background_command_notify_seconds: 10,
        bell_mode: TerminalBellMode::Visual,
        ..TerminalSettings::default()
    };
    service
        .update_terminal_settings(&settings)
        .expect("settings");
    assert_eq!(
        service
            .notify(command(9_999), WindowVisibility::Hidden)
            .await
            .expect("short"),
        NotificationDisposition::Disabled
    );
    assert_eq!(
        service
            .notify(command(10_000), WindowVisibility::Hidden)
            .await
            .expect("threshold"),
        NotificationDisposition::Submitted
    );
    assert_eq!(
        service
            .notify(
                DesktopNotificationEvent::TerminalBell {
                    session_id: SessionId::new()
                },
                WindowVisibility::Hidden
            )
            .await
            .expect("visual bell"),
        NotificationDisposition::Disabled
    );
    settings.background_command_notify_seconds = 0;
    settings.bell_mode = TerminalBellMode::Notification;
    service
        .update_terminal_settings(&settings)
        .expect("updated settings");
    assert_eq!(
        service
            .notify(command(99_000), WindowVisibility::Hidden)
            .await
            .expect("disabled command"),
        NotificationDisposition::Disabled
    );
    assert_eq!(
        service
            .notify(
                DesktopNotificationEvent::TerminalBell {
                    session_id: SessionId::new()
                },
                WindowVisibility::Minimized
            )
            .await
            .expect("notification bell"),
        NotificationDisposition::Submitted
    );
    service.clear_terminal_settings().expect("clear settings");
    assert_eq!(
        service
            .notify(
                DesktopNotificationEvent::TerminalBell {
                    session_id: SessionId::new()
                },
                WindowVisibility::Hidden
            )
            .await
            .expect("cleared"),
        NotificationDisposition::Disabled
    );
}

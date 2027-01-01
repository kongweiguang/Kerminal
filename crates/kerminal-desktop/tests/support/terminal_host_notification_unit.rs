//! Terminal notification bridge and shutdown reclamation regression tests.
//!
//! @author kongweiguang

use super::*;
use async_trait::async_trait;
use kerminal_application::{
    platform::{NotificationPayload, NotificationPort},
    preferences::settings::{DesktopNotificationSettings, TerminalBellMode, TerminalSettings},
};
use std::sync::Mutex;
use tokio::sync::Notify;

#[derive(Default)]
struct RecordingPort(Mutex<Vec<NotificationPayload>>);

#[async_trait]
impl NotificationPort for RecordingPort {
    /// Record what the notification service actually sends, avoiding tests depending on OS notifications.
    ///
    /// @author kongweiguang
    async fn send(&self, payload: NotificationPayload) -> AppResult<()> {
        self.0
            .lock()
            .map_err(|_| AppError::infrastructure("测试通知锁不可用"))?
            .push(payload);
        Ok(())
    }
}

/// The bridge forwards only terminal notifications, leaving clipboard to other subscribers, always using the current window state.
///
/// @author kongweiguang
#[tokio::test]
async fn forwards_background_terminal_events_without_writing_clipboard() {
    let port = Arc::new(RecordingPort::default());
    let service = DesktopNotificationService::new(
        port.clone(),
        DesktopNotificationSettings {
            enabled: true,
            throttle_ms: 0,
            ..DesktopNotificationSettings::default()
        },
    );
    let terminal = TerminalSettings {
        bell_mode: TerminalBellMode::Notification,
        ..TerminalSettings::default()
    };
    service
        .update_terminal_settings(&terminal)
        .expect("settings");
    let cancel = CancellationToken::new();
    let id = SessionId::new();
    deliver_terminal_notification(
        &service,
        TerminalHostSignal::DesktopNotification {
            session_id: id.clone(),
            session_generation: 0,
            title: None,
            body: "后台消息".to_owned(),
        },
        &cancel,
    )
    .await;
    assert!(port.0.lock().expect("port").is_empty());
    service
        .set_window_visibility(WindowVisibility::Hidden)
        .expect("visibility");
    deliver_terminal_notification(
        &service,
        TerminalHostSignal::ClipboardWrite {
            session_id: id.clone(),
            session_generation: 0,
            text: "clipboard".to_owned(),
        },
        &cancel,
    )
    .await;
    deliver_terminal_notification(
        &service,
        TerminalHostSignal::Bell {
            session_id: id,
            session_generation: 0,
            count: 2,
        },
        &cancel,
    )
    .await;
    assert_eq!(port.0.lock().expect("port").len(), 1);
}

/// When a system notification does not return promptly, keep the worker owner so timeout can still await reclaim with a new absolute deadline.
///
/// @author kongweiguang
#[tokio::test]
async fn shutdown_timeout_keeps_worker_for_retry() {
    let release = Arc::new(Notify::new());
    let worker = tokio::spawn({
        let release = release.clone();
        async move { release.notified().await }
    });
    let mut bridge = NotificationBridge {
        cancellation: CancellationToken::new(),
        worker: Some(worker),
    };
    assert!(
        bridge
            .shutdown_until(Instant::now() + Duration::from_millis(20))
            .await
            .is_err()
    );
    assert!(bridge.worker.is_some());
    release.notify_one();
    bridge
        .shutdown_until(Instant::now() + Duration::from_secs(1))
        .await
        .expect("join retry");
    assert!(bridge.worker.is_none());
}

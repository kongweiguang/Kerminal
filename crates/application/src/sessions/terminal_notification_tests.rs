//! 终端通知策略的后台、阈值、脱敏和跨事件冷却回归。
//!
//! @author kongweiguang

use super::*;
use crate::preferences::settings::DesktopNotificationSettings as PreferenceSettings;

#[derive(Default)]
struct RecordingPort {
    sent: Mutex<Vec<NotificationPayload>>,
}

#[async_trait]
impl NotificationPort for RecordingPort {
    /// 记录实际交付 payload，让测试同时验证过滤和系统通知边界。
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

/// 终端通知始终受后台限制；同一 session 的不同事件共享至少三秒冷却。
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

/// 饱和时拒绝新键，避免大量短命会话挤掉仍受三秒冷却保护的首个会话。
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
    // 避免慢机器构造 256 个通知时耗尽保护期；后续断言仍走实际发送路径。
    let now = Instant::now();
    for reservation in service
        .terminal_last_sent_at
        .lock()
        .expect("reservations")
        .values_mut()
    {
        reservation.0 = now;
    }
    let event = |session_id| DesktopNotificationEvent::TerminalNotification {
        session_id,
        title: None,
        body: String::new(),
    };
    assert_eq!(
        service
            .notify(event(SessionId::new()), WindowVisibility::Hidden)
            .await
            .expect("full"),
        NotificationDisposition::Throttled
    );
    assert_eq!(
        service
            .notify(event(first), WindowVisibility::Hidden)
            .await
            .expect("original cooldown"),
        NotificationDisposition::Throttled
    );
}

/// 只有已注入的终端设置允许符合阈值的命令和 notification 模式响铃；零秒表示关闭。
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

//! notify-rust system notification adapter.
//!
//! @author kongweiguang

use async_trait::async_trait;
use kerminal_application::{
    AppError, AppResult,
    platform::{NotificationPayload, NotificationPort},
};
use notify_rust::Notification;

/// Moves synchronous system-notification calls off the GPUI/Tokio UI execution path.
#[derive(Clone, Copy, Debug, Default)]
pub struct NotifyRustAdapter;

#[async_trait]
impl NotificationPort for NotifyRustAdapter {
    /// Strictly caps visible text length at the final native boundary and calls the OS notification API on a dedicated blocking thread.
    async fn send(&self, payload: NotificationPayload) -> AppResult<()> {
        if payload.title.trim().is_empty()
            || payload.title.len() > 72
            || payload.body.len() > 180
            || payload.title.contains('\0')
            || payload.body.contains('\0')
        {
            return Err(AppError::invalid("桌面通知文案超出安全限制"));
        }

        tokio::task::spawn_blocking(move || {
            Notification::new()
                .appname("Kerminal")
                .summary(&payload.title)
                .body(&payload.body)
                .show()
                .map(|_| ())
                .map_err(|error| AppError::infrastructure_with_source("系统通知服务不可用", error))
        })
        .await
        .map_err(|error| AppError::infrastructure_with_source("系统通知工作线程失败", error))?
    }
}

#[cfg(test)]
#[path = "../../tests/support/platform_notification_unit.rs"]
mod tests;

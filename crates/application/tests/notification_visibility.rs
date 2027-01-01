//! The visibility of notifications is shared among instances of the same service. For unknown initial states, background notifications must be disabled.
//!
//! @author kongweiguang

use std::sync::Arc;

use async_trait::async_trait;
use kerminal_application::{
    AppResult,
    platform::{
        DesktopNotificationService, NotificationPayload, NotificationPort, WindowVisibility,
    },
    preferences::settings::DesktopNotificationSettings,
};

#[derive(Clone, Copy)]
struct NoopNotificationPort;

#[async_trait]
impl NotificationPort for NoopNotificationPort {
    /// This test only checks the status of shared windows, without invoking any operating system notification APIs.
    async fn send(&self, _payload: NotificationPayload) -> AppResult<()> {
        Ok(())
    }
}

/// The window state setter must be applied to the same notification service instance that can be cloned by AppServices.
#[test]
fn notification_visibility_is_shared_and_defaults_to_foreground() {
    let service = DesktopNotificationService::new(
        Arc::new(NoopNotificationPort),
        DesktopNotificationSettings::default(),
    );
    let clone = service.clone();

    assert_eq!(
        service.window_visibility().expect("default visibility"),
        WindowVisibility::Foreground
    );
    clone
        .set_window_visibility(WindowVisibility::Minimized)
        .expect("update shared visibility");
    assert_eq!(
        service.window_visibility().expect("shared visibility"),
        WindowVisibility::Minimized
    );
}
